//! `TaskFolders.ts`, the half that lays a folder out: what a new one will hold (`plan`), its
//! creation with the rollback of a failed one, a repository added later, a branch renamed in
//! every checkout, and a worktree removed for good.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt as _;
use futures_util::stream;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::task_folders::{self as folders, Asker, Checkout, LayoutRun, Removing, TaskFolder};
use super::{known, lease, paths, projects};
use crate::orchestration::engine::Engine;
use crate::orchestration::{branch_name, workspace::project_setting};
use crate::vcs::driver::{self, GitCommandError};
use crate::vcs::worktree_create::Progress;
use crate::vcs::{git as vcs_git, refs, worktree as git};

/// Each worktree is a checkout: enough at once to finish four repositories together, few enough
/// to leave Git's server-wide process slots to running threads.
const REPOSITORY_CONCURRENCY: usize = 4;
const BRANCH_NAME_ATTEMPTS: usize = 50;
/// `TASK_FOLDER_DEFAULT_REPOSITORIES_MAX`.
const DEFAULT_REPOSITORIES_MAX: usize = 8;

/// `TaskFolderError`.
#[derive(Debug, Clone)]
pub struct TaskFolderError {
    pub operation: &'static str,
    pub detail: String,
    /// The Git failure behind it, as a client reads it.
    pub cause: Option<Value>,
}

impl TaskFolderError {
    pub fn to_wire(&self) -> Value {
        let mut wire =
            json!({"_tag": "TaskFolderError", "detail": self.detail, "operation": self.operation});
        if let Some(cause) = &self.cause {
            wire["cause"] = cause.clone();
        }
        wire
    }
}

type Result<T> = std::result::Result<T, TaskFolderError>;

fn refuse<T>(operation: &'static str, detail: impl Into<String>) -> Result<T> {
    Err(TaskFolderError {
        operation,
        detail: detail.into(),
        cause: None,
    })
}

fn failed<E: Detail>(operation: &'static str, prefix: &str) -> impl Fn(E) -> TaskFolderError {
    move |error| TaskFolderError {
        operation,
        detail: format!("{prefix}: {}", error.detail()),
        cause: error.cause(),
    }
}

/// `failureDetail`.
trait Detail {
    fn detail(&self) -> String;

    fn cause(&self) -> Option<Value> {
        None
    }
}

impl Detail for GitCommandError {
    fn detail(&self) -> String {
        self.detail.clone()
    }

    fn cause(&self) -> Option<Value> {
        Some(json!({"name": "GitCommandError", "message": self.message()}))
    }
}

impl Detail for std::io::Error {
    fn detail(&self) -> String {
        self.to_string()
    }
}

impl Detail for rusqlite::Error {
    fn detail(&self) -> String {
        self.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    pub name: String,
    pub path: String,
}

/// What a new task folder will hold, decided before anything is created.
#[derive(Debug, Clone)]
pub struct Plan {
    pub project_id: String,
    pub project_root: String,
    pub project_is_repository: bool,
    anchor: String,
    /// The tracked Git folders that get a worktree.
    pub repositories: Vec<Repository>,
    /// The ones found inside the project, not added or chosen by anyone. One that cannot get a
    /// worktree is left out of the folder instead of failing it.
    optional: HashSet<String>,
    /// Every tracked Git folder. None is linked into a plain project folder: a link is the original.
    tracked: Vec<String>,
    /// The project's own `worktreeLayout.create` makes the checkouts, whichever were selected.
    lays_out_folder: bool,
}

impl Plan {
    fn repository_paths(&self) -> Vec<String> {
        self.repositories.iter().map(|r| r.path.clone()).collect()
    }

    /// `requireSomeRepository`: refuses a plan for a plain project folder that leaves out every
    /// tracked repository, so an agent's worktree does not start as a folder with none of them.
    pub fn require_some_repository(&self) -> Result<()> {
        if self.project_is_repository
            || self.lays_out_folder
            || !self.repositories.is_empty()
            || self.tracked.is_empty()
        {
            return Ok(());
        }
        let tracked = self.tracked.len();
        refuse(
            "plan",
            if tracked > DEFAULT_REPOSITORIES_MAX {
                format!(
                    "The project tracks {tracked} repositories, more than the {DEFAULT_REPOSITORIES_MAX} a worktree gets by default, so the worktree would hold none of them."
                )
            } else {
                "None of the project's repositories can get a worktree, so the worktree would hold none of them.".into()
            },
        )
    }
}

/// `leftOutRepositoriesDetail`: what a thread shows for the optional repositories its task folder
/// went without.
pub fn left_out_detail(skipped: &[String]) -> Option<String> {
    let details: Vec<&str> = skipped.iter().map(|d| d.trim_end_matches('.')).collect();
    let them = if skipped.len() == 1 { "it" } else { "them" };
    (!skipped.is_empty()).then(|| format!("{}. Continued without {them}.", details.join("; ")))
}

async fn project(engine: &Engine, operation: &'static str, id: &str) -> Result<Value> {
    match folders::read_project(engine, id).await {
        Some(project) => Ok(project),
        None => refuse(operation, format!("Project {id} was not found.")),
    }
}

/// `trackedFolders`, with whether each is a repository and whether another one pins it.
struct Tracked {
    name: String,
    path: String,
    git: bool,
    submodule: bool,
    discovered: bool,
}

async fn tracked_folders(project: &Value) -> Vec<Tracked> {
    let project = project.clone();
    let read = move || {
        projects::project_folders(&project)
            .iter()
            .map(|folder| {
                let path = paths::resolve(&[folder["path"].as_str().unwrap_or_default()]);
                Tracked {
                    name: folder["name"].as_str().unwrap_or_default().to_owned(),
                    git: folders::is_repository(&path),
                    submodule: projects::is_submodule(&path, folders::is_repository),
                    discovered: folder["discovered"] == true,
                    path,
                }
            })
            .collect()
    };
    tokio::task::spawn_blocking(read).await.unwrap_or_default()
}

/// `withCommits`: a repository with no commit yet has nothing to branch from, so it is left out.
async fn with_commits(folders: &[&Tracked]) -> Vec<Repository> {
    let mut checks = Vec::new();
    for folder in folders {
        let repository = Repository {
            name: folder.name.clone(),
            path: folder.path.clone(),
        };
        checks.push(async move {
            let born = git::has_commit(&repository.path, "HEAD").await;
            born.unwrap_or(true).then_some(repository)
        });
    }
    let checked: Vec<_> = stream::iter(checks)
        .buffered(REPOSITORY_CONCURRENCY)
        .collect()
        .await;
    checked.into_iter().flatten().collect()
}

/// The deepest folder that holds both; every path on this host shares the root.
fn common_ancestor(mut ancestor: String, folder: &str) -> String {
    while !paths::is_within_root(folder, &ancestor) {
        ancestor = paths::dirname(&ancestor);
    }
    ancestor
}

/// `plan`. `None` when the project tracks no Git folder: its worktree is then a single checkout.
/// Without `chosen`, every tracked Git folder up to `DEFAULT_REPOSITORIES_MAX`, and none beyond.
pub async fn plan(
    engine: &Engine,
    project_id: &str,
    chosen: Option<&[String]>,
) -> Result<Option<Plan>> {
    let project = project(engine, "plan", project_id).await?;
    let project_root = paths::resolve(&[project["workspaceRoot"].as_str().unwrap_or_default()]);
    let classified = tracked_folders(&project).await;
    let tracked: Vec<&Tracked> = classified
        .iter()
        .filter(|folder| folder.git && !folder.submodule && folder.path != project_root)
        .collect();
    let lays_out_folder = projects::worktree_layout(&project_root).is_some();
    // An explicit choice still goes through the checks below, so it is refused, not dropped.
    if tracked.is_empty() && chosen.is_none_or(<[_]>::is_empty) && !lays_out_folder {
        return Ok(None);
    }
    let anchor = tracked.iter().fold(project_root.clone(), |anchor, folder| {
        common_ancestor(anchor, &folder.path)
    });
    let mut optional = HashSet::new();
    let repositories = match chosen {
        None => {
            // Counted after the unborn ones go, as the clients' checklist counts them.
            let mut eligible = with_commits(&tracked).await;
            if eligible.len() > DEFAULT_REPOSITORIES_MAX {
                eligible.clear();
            }
            // Nobody can add a folder inside the project, so every repository the scan reports
            // there is one nobody chose.
            optional = tracked
                .iter()
                .filter(|folder| {
                    folder.discovered && eligible.iter().any(|chosen| chosen.path == folder.path)
                })
                .map(|folder| folder.path.clone())
                .collect();
            eligible
        }
        Some(chosen) => {
            let mut selected: Vec<&Tracked> = Vec::new();
            for requested in chosen {
                let path = paths::resolve(&[requested]);
                let Some(folder) = classified.iter().find(|folder| folder.path == path) else {
                    let title = project["title"].as_str().unwrap_or_default();
                    return refuse(
                        "plan",
                        format!("\"{requested}\" is not a tracked folder of project \"{title}\"."),
                    );
                };
                // A submodule comes with its repository's worktree; clients cannot tell one apart.
                if folder.submodule {
                    continue;
                }
                if !folder.git || folder.path == project_root {
                    return refuse(
                        "plan",
                        format!(
                            "\"{requested}\" is not a Git repository, so it cannot get a worktree."
                        ),
                    );
                }
                if !selected.iter().any(|chosen| chosen.path == folder.path) {
                    selected.push(folder);
                }
            }
            with_commits(&selected).await
        }
    };
    Ok(Some(Plan {
        project_id: project_id.to_owned(),
        project_is_repository: folders::is_repository(&project_root),
        project_root,
        anchor,
        repositories,
        optional,
        tracked: tracked.iter().map(|folder| folder.path.clone()).collect(),
        lays_out_folder,
    }))
}

async fn branch_names(cwds: &[String]) -> std::result::Result<Vec<Vec<String>>, GitCommandError> {
    let mut lists = Vec::new();
    for cwd in cwds {
        lists.push(git::list_local_branch_names(cwd));
    }
    let listed: Vec<_> = stream::iter(lists)
        .buffered(REPOSITORY_CONCURRENCY)
        .collect()
        .await;
    listed.into_iter().collect()
}

/// Git stores branches as files, so a name also collides with one it nests under or contains.
fn collides(existing: &str, candidate: &str) -> bool {
    let nests = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    existing == candidate || nests(existing, candidate) || nests(candidate, existing)
}

fn free_branch_name<'a>(
    branch: &str,
    names: impl Iterator<Item = &'a String> + Clone,
) -> Result<String> {
    (1..=BRANCH_NAME_ATTEMPTS)
        .map(|attempt| match attempt {
            1 => branch.to_owned(),
            attempt => format!("{branch}-{attempt}"),
        })
        .find(|candidate| !names.clone().any(|existing| collides(existing, candidate)))
        .ok_or_else(|| TaskFolderError {
            operation: "create",
            detail: format!("No branch name based on \"{branch}\" is free in every repository."),
            cause: None,
        })
}

/// Where a branch starts, and the base recorded for it.
pub struct Start {
    pub ref_name: String,
    pub base_ref_name: String,
}

/// `repositoryStart`: `base` when the repository has it, else its default branch; the remote
/// commit of either when starting from origin.
async fn repository_start(
    cwd: &str,
    from_origin: bool,
    base: Option<&str>,
) -> std::result::Result<Start, GitCommandError> {
    // Clients send `HEAD` when no base was chosen; as a name it would match `origin/HEAD`.
    let wanted = base
        .map(|base| base.strip_prefix("refs/heads/").unwrap_or(base))
        .map(|base| base.strip_prefix("origin/").unwrap_or(base))
        .filter(|base| !matches!(*base, "" | "HEAD"));
    let local = |branch: &str| format!("refs/heads/{branch}");
    let remote = |branch: &str| format!("refs/remotes/origin/{branch}");
    let branch = match wanted {
        Some(wanted)
            if git::has_commit(cwd, &local(wanted)).await?
                || git::has_commit(cwd, &remote(wanted)).await? =>
        {
            Some(wanted.to_owned())
        }
        _ => match driver::resolve_default_branch_name(cwd, "origin", &[]).await {
            Some(branch) => Some(branch),
            None => driver::current_branch(cwd).await?,
        },
    };
    let mut start = "HEAD".to_owned();
    if let Some(branch) = branch {
        if git::has_commit(cwd, &local(&branch)).await? {
            start = branch;
        } else if git::has_commit(cwd, &remote(&branch)).await? {
            start = format!("origin/{branch}");
        }
    }
    if from_origin
        && start != "HEAD"
        && let Some(remote) = git::resolve_worktree_base_remote(cwd, &start).await?
        && let Some(fetched) = git::fetch_worktree_base_commit(cwd, &remote).await?
    {
        return Ok(Start {
            ref_name: fetched.commit_sha,
            base_ref_name: format!("refs/remotes/{}", fetched.remote_ref_name),
        });
    }
    Ok(Start {
        ref_name: start.clone(),
        base_ref_name: start,
    })
}

/// `allocateRoot`: a folder of its own, made here and not just found free, so two creations on one
/// branch do not share it.
fn allocate_root(
    settings: &Map<String, Value>,
    engine: &Engine,
    plan: &Plan,
    branch: &str,
) -> Result<String> {
    let default = engine.config.base_dir.join("worktrees");
    let setting = settings.get("worktreesDirectory").and_then(Value::as_str);
    let Some(parent) =
        known::resolve_worktrees_directory(setting.unwrap_or_default(), &default.to_string_lossy())
    else {
        return refuse(
            "create",
            "The worktree location must be an absolute folder on this machine, not a drive root. Change it in Settings → Worktrees.",
        );
    };
    let hash = Sha256::digest(format!("{}\0{}\0{branch}", plan.project_id, plan.anchor));
    let hash: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let mut prefix = String::new();
    for character in branch.replace('/', "-").chars() {
        if prefix.len() + character.len_utf8() > 23 {
            break;
        }
        prefix.push(character);
    }
    let named = match paths::basename(&plan.anchor) {
        name if name.is_empty() => "workspace".to_owned(),
        name => name,
    };
    let base = paths::join(&[&parent, &named, &format!("{prefix}-{hash}")]);
    let failed = failed("create", "Could not create the worktree folder");
    std::fs::create_dir_all(paths::dirname(&base)).map_err(&failed)?;
    for suffix in 1.. {
        let root = match suffix {
            1 => base.clone(),
            suffix => format!("{base}-{suffix}"),
        };
        match std::fs::create_dir(&root) {
            Ok(()) => return Ok(root),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(failed(error)),
        }
    }
    unreachable!("the suffixes do not end")
}

/// Whether something other than an empty folder is there.
fn occupied(target: &str) -> bool {
    let path = Path::new(target);
    path.exists()
        && (!path.is_dir()
            || std::fs::read_dir(path).map_or(true, |mut entries| entries.next().is_some()))
}

/// `unadoptable`: why a checkout the layout command left is not one this service can later remove,
/// restore and rename.
async fn unadoptable(checkout: &Checkout, branch: &str) -> Option<String> {
    let Checkout {
        repository,
        worktree,
    } = checkout;
    if !folders::is_own_worktree(checkout) {
        return Some(format!("{worktree} is not a Git worktree of {repository}"));
    }
    // Asked of Git: a reftable repository's HEAD file names no branch.
    let head = driver::current_branch(worktree).await.ok().flatten();
    (head.as_deref() != Some(branch)).then(|| format!("{worktree} is not on the branch {branch}"))
}

/// Told what a creation reached; `cancelled` stops it between checkouts.
pub trait Watcher: Sync {
    /// As soon as the folder is recorded, so a cancelled caller knows what to remove.
    fn claimed(&self, _folder: &TaskFolder, _branch: &str) {}
    fn repository(&self, _name: &str, _done: usize, _total: usize) {}
    fn cancelled(&self) -> impl Future<Output = ()> + Send {
        std::future::pending()
    }
}

pub struct Unwatched;

impl Watcher for Unwatched {}

pub struct Request<'a> {
    pub plan: &'a Plan,
    pub branch: &'a str,
    /// Where the project folder's branch starts; unused when it is not a repository.
    pub project_start: Start,
    /// The branch the thread starts from, for the repositories that have it.
    pub base_branch: Option<&'a str>,
    pub start_from_origin: bool,
    pub asker: &'a Asker,
    pub progress: Option<Arc<dyn Progress>>,
}

pub struct Created {
    pub folder: TaskFolder,
    /// The requested one unless a selected repository already has it.
    pub branch: String,
    /// The project's own command made the checkouts, from whatever start it chose.
    pub laid_out_by_project: bool,
    pub repositories_from_origin: bool,
    /// Why each optional repository that could not get a worktree was left out.
    pub left_out: Vec<String>,
}

/// What a creation made so far, for its rollback.
#[derive(Default)]
struct Attempt {
    /// A layout command may check out a branch that was already there; a rollback leaves it.
    had_branch: HashSet<String>,
    layout_started: bool,
    /// Where this attempt made the branch: a checkout that fails halfway leaves it behind.
    branch_made_in: Mutex<Vec<String>>,
}

impl Attempt {
    fn made_in(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.branch_made_in
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Only a checkout this attempt ran counts, and not one Git refused because another creation
    /// made the branch first.
    fn record_branch<T>(
        &self,
        missing_in: &HashSet<&str>,
        cwd: &str,
        made: &std::result::Result<T, GitCommandError>,
    ) {
        let refused = made
            .as_ref()
            .is_err_and(|error| error.operation == "GitVcsDriver.createWorktree.createBranch");
        if missing_in.contains(cwd) && !refused {
            self.made_in().push(cwd.to_owned());
        }
    }
}

fn mapped(folder: &TaskFolder, source: &str) -> String {
    paths::join(&[&folder.root, &paths::relative(&folder.anchor, source)])
}

fn recorded(checkout: &Checkout, name: &str) -> Value {
    json!({
        "repositoryPath": checkout.repository,
        "worktreePath": checkout.worktree,
        "name": name,
    })
}

async fn create_worktree(
    engine: &Engine,
    checkout: &Checkout,
    start: &Start,
    branch: Option<&str>,
    progress: Option<Arc<dyn Progress>>,
) -> std::result::Result<(), GitCommandError> {
    let mut request = json!({
        "cwd": checkout.repository,
        "refName": start.ref_name,
        "path": checkout.worktree,
    });
    if let Some(branch) = branch {
        request["newRefName"] = json!(branch);
        request["baseRefName"] = json!(start.base_ref_name);
    }
    let submodules = crate::vcs::project_submodules(engine, &checkout.repository).await;
    refs::create_worktree_with(&request, "", progress, submodules.as_deref())
        .await
        .map(|_| ())
}

/// `create`: the folder and every worktree on one branch name. A failure removes what this call
/// created.
pub async fn create(
    engine: &Engine,
    request: Request<'_>,
    watcher: &impl Watcher,
) -> Result<Created> {
    let plan = request.plan;
    let list_failed = failed("create", "Could not list branches");
    let names = branch_names(&plan.repository_paths())
        .await
        .map_err(&list_failed)?;
    let project_names = if plan.project_is_repository {
        git::list_local_branch_names(&plan.project_root)
            .await
            .map_err(&list_failed)?
    } else {
        Vec::new()
    };
    let taken = names.iter().flatten().chain(&project_names);
    // A temporary name nests under its prefix, which a repository may hold as a branch.
    let nested = |existing: &String| request.branch.starts_with(&format!("{existing}/"));
    let requested = if branch_name::is_temporary(request.branch) && taken.clone().any(nested) {
        branch_name::flatten_temporary(request.branch)
    } else {
        request.branch.to_owned()
    };
    // A name the project folder already has is Git's to refuse, as for a single worktree.
    let branch = if project_names.iter().any(|name| collides(name, &requested)) {
        requested
    } else {
        free_branch_name(&requested, taken)?
    };
    let settings = crate::server_config::read_settings(&engine.config.settings_path());
    let root = allocate_root(&settings, engine, plan, &branch)?;
    let mut folder = TaskFolder {
        project_id: plan.project_id.clone(),
        project_root: plan.project_root.clone(),
        anchor: plan.anchor.clone(),
        project_path: paths::join(&[&root, &paths::relative(&plan.anchor, &plan.project_root)]),
        project_is_worktree: plan.project_is_repository,
        repositories: Vec::new(),
        root,
    };
    // Where this attempt may make the branch: none of them had it when listed.
    let missing_in: HashSet<&str> = plan
        .repositories
        .iter()
        .zip(&names)
        .filter(|(_, names)| !names.contains(&branch))
        .map(|(repository, _)| repository.path.as_str())
        .chain(
            (plan.project_is_repository && !project_names.contains(&branch))
                .then_some(plan.project_root.as_str()),
        )
        .collect();
    let mut attempt = Attempt::default();
    let filled = fill(
        engine,
        &request,
        &branch,
        &missing_in,
        &mut folder,
        &mut attempt,
        watcher,
    )
    .await;
    match filled {
        Ok(filled) => Ok(Created {
            laid_out_by_project: filled.laid_out_by_project,
            repositories_from_origin: filled.from_origin,
            left_out: filled.left_out,
            folder,
            branch,
        }),
        Err(error) => {
            roll_back(engine, plan, &folder, &branch, attempt, request.asker).await;
            Err(error)
        }
    }
}

#[derive(Default)]
struct Filled {
    laid_out_by_project: bool,
    from_origin: bool,
    left_out: Vec<String>,
}

fn cancelled<T>() -> Result<T> {
    refuse("create", "Worktree setup cancelled.")
}

fn checked_out_from(plan: &Plan) -> Vec<String> {
    plan.project_is_repository
        .then(|| plan.project_root.clone())
        .into_iter()
        .chain(plan.tracked.iter().cloned())
        .collect()
}

async fn fill(
    engine: &Engine,
    request: &Request<'_>,
    branch: &str,
    missing_in: &HashSet<&str>,
    folder: &mut TaskFolder,
    attempt: &mut Attempt,
    watcher: &impl Watcher,
) -> Result<Filled> {
    let plan = request.plan;
    let failure = "Could not create the worktrees";
    // Recorded before any checkout, so an interrupted creation is still found and removed.
    let unread = |_| TaskFolderError {
        operation: "read",
        detail: "Could not read task folders.".into(),
        cause: None,
    };
    folders::put(engine, folder).await.map_err(unread)?;
    watcher.claimed(folder, branch);
    let (id, root) = (&plan.project_id, &plan.project_root);
    match folders::layout_command(engine, id, root, "create", request.asker).await {
        None => {}
        Some(Err(refusal)) => return refuse("create", folders::layout_refused(&refusal)),
        Some(Ok(command)) => {
            let laid_out = tokio::select! {
                laid_out = lay_out(engine, request, &command, branch, folder, attempt) => Some(laid_out),
                () = watcher.cancelled() => None,
            };
            // Whatever the command checked out where a repository belongs is the thread's. Adopted
            // even when the command failed, so the rollback removes it instead of leaking it.
            let mut refused = Vec::new();
            for repository in &plan.tracked {
                let checkout = Checkout {
                    repository: repository.clone(),
                    worktree: mapped(folder, repository),
                };
                if !folders::is_repository(&checkout.worktree) {
                    continue;
                }
                match unadoptable(&checkout, branch).await {
                    None => folder
                        .repositories
                        .push(recorded(&checkout, &paths::basename(repository))),
                    Some(reason) => refused.push(reason),
                }
            }
            match laid_out {
                None => return cancelled(),
                Some(laid_out) => laid_out?,
            }
            if !Path::new(&folder.project_path).exists() {
                return refuse(
                    "create",
                    format!(
                        "The project's worktree layout command left no folder at {}.",
                        folder.project_path
                    ),
                );
            }
            let is_checkout =
                plan.project_is_repository && folders::is_repository(&folder.project_path);
            if is_checkout {
                let project = Checkout {
                    repository: plan.project_root.clone(),
                    worktree: folder.project_path.clone(),
                };
                refused.extend(unadoptable(&project, branch).await);
            }
            if !refused.is_empty() {
                return refuse(
                    "create",
                    format!(
                        "The project's worktree layout command must make each checkout with git worktree add on the thread's branch: {}.",
                        refused.join("; ")
                    ),
                );
            }
            folder.project_is_worktree = is_checkout;
            folders::put(engine, folder).await.map_err(unread)?;
            return Ok(Filled {
                laid_out_by_project: true,
                ..Filled::default()
            });
        }
    }
    if plan.project_is_repository {
        std::fs::create_dir_all(paths::dirname(&folder.project_path))
            .map_err(failed("create", failure))?;
        let checkout = Checkout {
            repository: plan.project_root.clone(),
            worktree: folder.project_path.clone(),
        };
        let start = &request.project_start;
        let progress = request.progress.clone();
        let made = create_worktree(engine, &checkout, start, Some(branch), progress).await;
        attempt.record_branch(missing_in, &plan.project_root, &made);
        made.map_err(failed("create", failure))?;
    } else {
        folders::link_folder(&plan.project_root, &folder.project_path, &plan.tracked)
            .map_err(failed("create", failure))?;
    }
    let filled = fill_repositories(
        engine, request, branch, missing_in, folder, attempt, watcher,
    )
    .await?;
    folders::put(engine, folder).await.map_err(unread)?;
    Ok(filled)
}

async fn lay_out(
    engine: &Engine,
    request: &Request<'_>,
    command: &str,
    branch: &str,
    folder: &TaskFolder,
    attempt: &mut Attempt,
) -> Result<()> {
    let sources = checked_out_from(request.plan);
    let run = LayoutRun {
        kind: "create",
        command,
        asker: request.asker,
        branch,
        base: request.base_branch.unwrap_or_default(),
        repositories: request.plan.repository_paths(),
    };
    // Listed only in the command's turn: a branch that appeared during the wait is not this
    // attempt's to delete. Noted only once the command is cleared to start.
    let listed = async {
        branch_names(&sources)
            .await
            .map(Some)
            .map_err(|error| format!("Could not list branches: {}", error.detail))
    };
    let started = |names: Vec<Vec<String>>| {
        let (had, made): (Vec<_>, Vec<_>) = sources
            .iter()
            .zip(names)
            .partition(|(_, names)| names.iter().any(|name| name == branch));
        attempt.had_branch = had.into_iter().map(|(source, _)| source.clone()).collect();
        *attempt.made_in() = made.into_iter().map(|(source, _)| source.clone()).collect();
        attempt.layout_started = true;
    };
    folders::run_layout_command(engine, folder, run, listed, started)
        .await
        .map_err(|detail| TaskFolderError {
            operation: "create",
            detail,
            cause: None,
        })
}

/// What one repository's checkout came to; `None` where the project's own checkout already
/// provided the repository.
type Made = Option<(Checkout, bool)>;

async fn create_repository_worktree(
    engine: &Engine,
    request: &Request<'_>,
    folder: &TaskFolder,
    repository: &Repository,
    branch: &str,
    missing_in: &HashSet<&str>,
    attempt: &Attempt,
) -> Result<Made> {
    let checkout = Checkout {
        repository: repository.path.clone(),
        worktree: mapped(folder, &repository.path),
    };
    let worktree = &checkout.worktree;
    // A link counts even to an empty folder: Git would write the worktree through it.
    if Path::new(worktree).is_symlink() || occupied(worktree) {
        return Ok(None);
    }
    let prefix = format!("Could not create the {} worktree", repository.name);
    std::fs::create_dir_all(paths::dirname(worktree)).map_err(failed("create", &prefix))?;
    let git_failed = failed("create", &prefix);
    let start = repository_start(
        &repository.path,
        request.start_from_origin,
        request.base_branch,
    )
    .await
    .map_err(&git_failed)?;
    let made = create_worktree(engine, &checkout, &start, Some(branch), None).await;
    attempt.record_branch(missing_in, &repository.path, &made);
    if let Err(error) = made {
        // Git keeps a worktree whose post-checkout hook failed. The rollback no longer prunes,
        // since a prune can break a concurrent `git worktree add`.
        remove_unfinished(&checkout, None).await;
        return Err(git_failed(error));
    }
    let from_origin = start.ref_name != start.base_ref_name;
    Ok(Some((checkout, from_origin)))
}

async fn remove_unfinished(checkout: &Checkout, delete_branch: Option<&str>) {
    if occupied(&checkout.worktree)
        && let Err(error) = folders::remove_checkout(checkout, true, delete_branch).await
    {
        eprintln!(
            "could not remove an unfinished worktree {}: {}",
            checkout.worktree,
            error.message()
        );
    }
}

async fn fill_repositories(
    engine: &Engine,
    request: &Request<'_>,
    branch: &str,
    missing_in: &HashSet<&str>,
    folder: &mut TaskFolder,
    attempt: &Attempt,
    watcher: &impl Watcher,
) -> Result<Filled> {
    let plan = request.plan;
    let total = plan.repositories.len();
    // A repository inside another waits for the one that holds it.
    let mut levels: HashMap<usize, Vec<&Repository>> = HashMap::new();
    for repository in &plan.repositories {
        let holders = plan
            .repositories
            .iter()
            .filter(|other| {
                other.path != repository.path
                    && paths::is_within_root(&repository.path, &other.path)
            })
            .count();
        levels.entry(holders).or_default().push(repository);
    }
    let mut levels: Vec<_> = levels.into_iter().collect();
    levels.sort_by_key(|(level, _)| *level);
    let mut filled = Filled::default();
    let mut first_left_out = None;
    // Whatever the project put at a skipped path also stands for the repositories inside it.
    let mut skipped: Vec<String> = Vec::new();
    let done = AtomicUsize::new(0);
    for (_, repositories) in levels {
        let stopped = tokio::select! {
            biased;
            () = watcher.cancelled() => true,
            () = std::future::ready(()) => false,
        };
        if stopped {
            return cancelled();
        }
        // Every checkout runs to its end: one stopped halfway is registered in its repository
        // without being known here, so nothing would remove it.
        let mut checkouts = Vec::new();
        for repository in &repositories {
            let inside_skipped = skipped
                .iter()
                .any(|outer| paths::is_within_root(&repository.path, outer));
            let (folder, done) = (&*folder, &done);
            checkouts.push(async move {
                let made = if inside_skipped {
                    Ok(None)
                } else {
                    create_repository_worktree(
                        engine, request, folder, repository, branch, missing_in, attempt,
                    )
                    .await
                };
                if made.is_ok() {
                    let done = done.fetch_add(1, Ordering::Relaxed) + 1;
                    watcher.repository(&repository.name, done, total);
                }
                made
            });
        }
        let made: Vec<Result<Made>> = stream::iter(checkouts)
            .buffered(REPOSITORY_CONCURRENCY)
            .collect()
            .await;
        // A found repository that failed on its own, and left no checkout behind, is left out;
        // anything else fails the folder, whose rollback then removes what is recorded.
        let mut fatal = None;
        for (repository, made) in repositories.iter().zip(made) {
            match made {
                Ok(None) => skipped.push(repository.path.clone()),
                Ok(Some((checkout, from_origin))) => {
                    filled.from_origin |= from_origin;
                    folder
                        .repositories
                        .push(recorded(&checkout, &repository.name));
                }
                Err(error)
                    if plan.optional.contains(&repository.path)
                        && !occupied(&mapped(folder, &repository.path)) =>
                {
                    // A branch the failed checkout may have made stays, even if a later failure
                    // rolls the folder back: Git does not say whether this attempt made it, and
                    // deleting one another creation made would break that one.
                    attempt.made_in().retain(|cwd| *cwd != repository.path);
                    eprintln!(
                        "left {} out of task folder {}: {}",
                        repository.path, folder.root, error.detail
                    );
                    filled.left_out.push(error.detail.clone());
                    first_left_out.get_or_insert(error);
                }
                Err(error) => {
                    fatal.get_or_insert(error);
                }
            }
        }
        if let Some(error) = fatal {
            return Err(error);
        }
    }
    // A plain folder holds nothing of its own, so one left with no repository is no worktree.
    match first_left_out {
        Some(error) if !plan.project_is_repository && folder.repositories.is_empty() => Err(error),
        _ => Ok(filled),
    }
}

async fn roll_back(
    engine: &Engine,
    plan: &Plan,
    folder: &TaskFolder,
    branch: &str,
    attempt: Attempt,
    asker: &Asker,
) {
    let branch_made_in = std::mem::take(&mut *attempt.made_in());
    if !attempt.layout_started {
        folders::never_laid_out().insert(folder.root.clone());
    }
    // Recorded first: a checkout the rollback cannot remove must still be known afterwards.
    if let Err(error) = folders::put(engine, folder).await {
        eprintln!("could not record task folder {}: {error}", folder.root);
    }
    let removing = Removing {
        forget: true,
        asker,
        leftovers: true,
        delete_branch: Some(branch),
        keep_branch_in: attempt.had_branch,
    };
    match folders::remove(engine, folder, &removing, &folders::Unasked { force: true }).await {
        Ok(removal) if removal.kept.is_empty() => {}
        Ok(removal) => eprintln!(
            "a failed task folder {} was not fully removed: {:?}",
            folder.root, removal.kept
        ),
        Err(error) => eprintln!("could not remove task folder {}: {error}", folder.root),
    }
    // A checkout the layout command made and this service refused was deleted as files. Only
    // then: a prune can delete a concurrent `git worktree add`'s folder before Git locks it.
    if attempt.layout_started {
        for cwd in checked_out_from(plan) {
            let _ = vcs_git::prune_worktrees(&cwd).await;
        }
    }
    // Only now that no checkout is registered on it; most went with their checkout.
    for cwd in branch_made_in {
        let _ = git::delete_local_branch(&cwd, branch, true).await;
    }
}

/// `startsFromOrigin`: the project's setting for where new worktrees start.
fn starts_from_origin(engine: &Engine, project_id: &str) -> bool {
    let settings = crate::server_config::read_settings(&engine.config.settings_path());
    project_setting(&settings, project_id, "newWorktreesStartFromOrigin")
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// `createForProjectFolder`: the worktree an existing thread asks for in its project folder.
/// `None` for one that stays a single worktree: no project, nothing tracked, a path of its own, or
/// an existing branch.
pub async fn create_for_project_folder(
    engine: &Engine,
    input: &Value,
    asker: &Asker,
) -> Result<Option<Value>> {
    let text = |key: &str| input[key].as_str();
    let (Some(cwd), Some(ref_name), Some(branch)) =
        (text("cwd"), text("refName"), text("newRefName"))
    else {
        return Ok(None);
    };
    if !input["path"].is_null() {
        return Ok(None);
    }
    let shells = engine
        .read(crate::orchestration::shell::read_project_shells)
        .await
        .map_err(failed("plan", "Could not read the project"))?;
    let Some(id) = shells
        .iter()
        .find(|project| project["workspaceRoot"] == cwd)
        .and_then(|project| project["id"].as_str())
    else {
        return Ok(None);
    };
    let Some(plan) = plan(engine, id, None).await? else {
        return Ok(None);
    };
    let base = text("baseRefName").unwrap_or(ref_name);
    let created = create(
        engine,
        Request {
            // The result has no room for a warning, so no repository may be left out unannounced.
            plan: &Plan {
                optional: HashSet::new(),
                ..plan
            },
            branch,
            project_start: Start {
                ref_name: ref_name.to_owned(),
                base_ref_name: base.to_owned(),
            },
            base_branch: Some(base),
            start_from_origin: starts_from_origin(engine, id),
            asker,
            progress: None,
        },
        &Unwatched,
    )
    .await?;
    Ok(Some(json!({
        "worktree": {"path": created.folder.project_path, "refName": created.branch},
    })))
}

/// `requireTaskFolder`.
async fn require(engine: &Engine, operation: &'static str, target: &str) -> Result<TaskFolder> {
    match folders::find(engine, target).await {
        Ok(Some(folder)) => Ok(folder),
        Ok(None) => refuse(
            operation,
            format!("\"{target}\" is not inside a task folder."),
        ),
        Err(_) => refuse("read", "Could not read task folders."),
    }
}

/// `openLinkedPath`: makes room for a worktree at `relative` inside a linked folder, where a link
/// on the way becomes a real folder linking its other entries. Whether it could: anything there
/// that this service did not link stays.
fn open_linked_path(source: &str, target: &str, relative: &str) -> std::io::Result<bool> {
    let destination = paths::join(&[source, relative]);
    let (mut source, mut target) = (source.to_owned(), target.to_owned());
    let segments: Vec<&str> = relative.split('/').collect();
    for (index, segment) in segments.iter().enumerate() {
        source = paths::join(&[&source, segment]);
        target = paths::join(&[&target, segment]);
        let last = index + 1 == segments.len();
        if let Ok(link) = std::fs::read_link(&target) {
            if paths::resolve(&[&paths::dirname(&target), &link.to_string_lossy()]) != source {
                return Ok(false);
            }
            std::fs::remove_file(&target)?;
            if !last {
                folders::link_folder(&source, &target, std::slice::from_ref(&destination))?;
            }
        } else if !last {
            std::fs::create_dir_all(&target)?;
        }
    }
    Ok(true)
}

/// `addRepository`: gives a tracked Git folder its worktree in a thread's task folder, on the
/// thread's branch.
pub async fn add_repository(
    engine: &Engine,
    thread_id: &str,
    requested: &str,
    start_from_origin: Option<bool>,
) -> Result<Value> {
    const OPERATION: &str = "add-repository";
    let id = thread_id.to_owned();
    let thread = engine
        .read(move |connection| {
            crate::orchestration::sink::read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &id,
            )
        })
        .await
        .map_err(failed(OPERATION, "Could not read the thread"))?
        .unwrap_or_default();
    let (Some(worktree), Some(recorded_branch), Some(project_id)) = (
        thread["worktreePath"].as_str(),
        thread["branch"].as_str(),
        thread["projectId"].as_str(),
    ) else {
        return refuse(OPERATION, "This thread does not work in a worktree.");
    };
    let from_origin = start_from_origin.unwrap_or_else(|| starts_from_origin(engine, project_id));
    let found = require(engine, OPERATION, worktree).await?;
    let _lease = lease::exclusive(&found.project_path).await;
    // Read again under the lease: another add may have landed.
    let mut folder = require(engine, OPERATION, &found.root).await?;
    // The thread's record lags a rename of its branch, so a checkout says which one it is.
    let checked_out = folder
        .project_checkout()
        .or_else(|| folder.repositories().into_iter().next());
    let branch = match checked_out {
        Some(checkout) => driver::current_branch(&checkout.worktree)
            .await
            .ok()
            .flatten(),
        None => None,
    }
    .unwrap_or_else(|| recorded_branch.to_owned());
    let project = project(engine, OPERATION, &folder.project_id).await?;
    let repository = paths::resolve(&[requested]);
    let tracked = tracked_folders(&project).await;
    let Some(tracked) = tracked
        .into_iter()
        .find(|tracked| tracked.path == repository)
    else {
        return refuse(
            OPERATION,
            format!("\"{requested}\" is not a tracked folder of the project."),
        );
    };
    let name = tracked.name;
    if !tracked.git {
        return refuse(
            OPERATION,
            format!("\"{requested}\" is not a Git repository."),
        );
    }
    if tracked.submodule {
        return refuse(
            OPERATION,
            format!("{name} is a submodule, so it comes with its repository."),
        );
    }
    if folder
        .repositories()
        .iter()
        .any(|c| c.repository == repository)
    {
        return refuse(
            OPERATION,
            format!("{name} already has a worktree in this thread."),
        );
    }
    if !paths::is_within_root(&repository, &folder.anchor) {
        return refuse(
            OPERATION,
            format!(
                "{name} lies outside the folders this thread's worktree was laid out for. Start a new worktree thread to include it."
            ),
        );
    }
    let checkout = Checkout {
        worktree: mapped(&folder, &repository),
        repository,
    };
    let inside_linked_project = !folder.project_is_worktree
        && paths::is_within_root(&checkout.repository, &folder.project_root)
        && checkout.repository != folder.project_root;
    // The link can be the path itself or a folder above it.
    let was_linked = inside_linked_project
        && std::fs::canonicalize(&checkout.worktree)
            .ok()
            .is_some_and(|linked| {
                std::fs::canonicalize(&checkout.repository).is_ok_and(|real| real == linked)
            });
    let opened = !inside_linked_project
        || open_linked_path(
            &folder.project_root,
            &folder.project_path,
            &paths::relative(&folder.project_root, &checkout.repository),
        )
        .map_err(failed(OPERATION, "Could not prepare the folder"))?;
    if !opened || occupied(&checkout.worktree) {
        return refuse(
            OPERATION,
            format!(
                "{} already holds files, so no worktree can go there.",
                checkout.worktree
            ),
        );
    }
    let existing = git::list_local_branch_names(&checkout.repository)
        .await
        .map_err(failed(OPERATION, "Could not list branches"))?
        .contains(&branch);
    let made_branch = (!existing).then_some(branch.as_str());
    let made = add_checkout(engine, &checkout, &branch, existing, from_origin)
        .await
        .map_err(|error| {
            failed(OPERATION, &format!("Could not create the {name} worktree"))(error)
        });
    let stored = match made {
        Err(error) => Err(error),
        Ok(()) => {
            folder.repositories.push(recorded(&checkout, &name));
            folders::put(engine, &folder)
                .await
                .map_err(|_| TaskFolderError {
                    operation: "read",
                    detail: "Could not read task folders.".into(),
                    cause: None,
                })
        }
    };
    if let Err(error) = stored {
        // Git keeps a worktree whose post-checkout hook failed; nothing records it, so it goes.
        remove_unfinished(&checkout, made_branch).await;
        // The link the worktree took the place of comes back. Git may or may not have left an
        // empty folder where it was.
        if was_linked {
            let _ = std::fs::remove_dir(&checkout.worktree);
            if let Err(error) = std::os::unix::fs::symlink(&checkout.repository, &checkout.worktree)
            {
                eprintln!("could not link {} again: {error}", checkout.worktree);
            }
        }
        return Err(error);
    }
    Ok(folder.to_wire())
}

async fn add_checkout(
    engine: &Engine,
    checkout: &Checkout,
    branch: &str,
    existing: bool,
    from_origin: bool,
) -> std::result::Result<(), GitCommandError> {
    let folder = paths::dirname(&checkout.worktree);
    std::fs::create_dir_all(&folder).map_err(|error| {
        GitCommandError::new("add-repository", "mkdir", &folder, error.to_string())
    })?;
    let made = async {
        if existing {
            // The thread's branch is already there, so it is checked out, not started again.
            let start = Start {
                ref_name: branch.to_owned(),
                base_ref_name: branch.to_owned(),
            };
            return create_worktree(engine, checkout, &start, None, None).await;
        }
        let start = repository_start(&checkout.repository, from_origin, None).await?;
        create_worktree(engine, checkout, &start, Some(branch), None).await
    };
    made.await
}

pub enum RemoveError {
    Folder(TaskFolderError),
    Git(GitCommandError),
}

/// `removeWorktree`: the worktree at `path` for good, or the whole task folder when `path` is its
/// root or project folder. Refuses while a registered project's folder lies inside what would go.
pub async fn remove_worktree(
    engine: &Engine,
    cwd: &str,
    path: &str,
    force: bool,
    asker: &Asker,
) -> std::result::Result<(), RemoveError> {
    let refused = |detail: String| {
        RemoveError::Folder(TaskFolderError {
            operation: "remove",
            detail,
            cause: None,
        })
    };
    let target = paths::resolve(&[cwd, path]);
    let folder = folders::find(engine, &target)
        .await
        .map_err(|_| {
            RemoveError::Folder(TaskFolderError {
                operation: "read",
                detail: "Could not read task folders.".into(),
                cause: None,
            })
        })?
        .filter(|folder| target == folder.root || target == folder.project_path);
    // A project added through a symbolic link into the worktree only matches once resolved.
    let spellings = |path: String| [folders::real(&path), path];
    let removed: Vec<String> = match &folder {
        None => vec![target],
        Some(folder) => std::iter::once(folder.root.clone())
            .chain(folder.repositories().into_iter().map(|c| c.worktree))
            .collect(),
    };
    let removed: Vec<String> = removed.into_iter().flat_map(spellings).collect();
    let shells = engine
        .read(crate::orchestration::shell::read_project_shells)
        .await
        .map_err(|error| {
            refused(format!(
                "Could not check which projects use the worktree: {error}"
            ))
        })?;
    for project in &shells {
        let root = paths::resolve(&[project["workspaceRoot"].as_str().unwrap_or_default()]);
        let roots = spellings(root);
        let inside = removed.iter().any(|removed| {
            roots
                .iter()
                .any(|root| known::is_same_or_inside_project(removed, root))
        });
        if inside {
            return Err(refused(format!(
                "The worktree is still used by the project \"{}\".",
                project["title"].as_str().unwrap_or_default()
            )));
        }
    }
    let Some(folder) = folder else {
        return refs::remove_worktree(cwd, path, force)
            .await
            .map_err(RemoveError::Git);
    };
    let removing = Removing {
        forget: true,
        asker,
        leftovers: force,
        delete_branch: None,
        keep_branch_in: HashSet::new(),
    };
    let removal = folders::remove(engine, &folder, &removing, &folders::Unasked { force })
        .await
        .map_err(|_| refused("Could not read task folders.".into()))?;
    if removal.kept.is_empty() {
        return Ok(());
    }
    let kept: Vec<String> = removal
        .kept
        .iter()
        .map(|(path, reason)| format!("{path} ({reason})"))
        .collect();
    Err(refused(format!("Kept {}.", kept.join(", "))))
}

/// The forced removal of a folder a launch or handoff made and then gave up. Whether nothing of it
/// was kept.
pub async fn discard(
    engine: &Engine,
    root: &str,
    branch: Option<&str>,
    asker: &Asker,
) -> std::result::Result<(), String> {
    let folder = folders::find(engine, root)
        .await
        .map_err(|error| error.to_string())?
        .filter(|folder| folder.root == root);
    let Some(folder) = folder else {
        return Ok(());
    };
    let removing = Removing {
        forget: true,
        asker,
        leftovers: true,
        delete_branch: branch,
        keep_branch_in: HashSet::new(),
    };
    let removal = folders::remove(
        engine,
        &folder,
        &removing,
        &folders::Unasked { force: true },
    )
    .await
    .map_err(|error| error.to_string())?;
    if removal.kept.is_empty() {
        return Ok(());
    }
    let kept: Vec<&str> = removal.kept.iter().map(|(path, _)| path.as_str()).collect();
    Err(format!("Kept {}.", kept.join(", ")))
}

/// `renameBranch`: one name free in every checkout, everywhere or nowhere.
pub async fn rename_branch(
    engine: &Engine,
    root: &str,
    old: &str,
    new: &str,
    exact: bool,
) -> Result<String> {
    let folder = require(engine, "create", root).await?;
    let cwds: Vec<String> = folder
        .project_checkout()
        .into_iter()
        .chain(folder.repositories())
        .map(|checkout| checkout.worktree)
        .collect();
    if cwds.is_empty() || old == new {
        return Ok(old.to_owned());
    }
    let rename_failed = failed("create", "Could not rename the branch");
    let branch = if exact {
        new.to_owned()
    } else {
        let names = branch_names(&cwds).await.map_err(&rename_failed)?;
        free_branch_name(new, names.iter().flatten().filter(|name| *name != old))?
    };
    for (index, cwd) in cwds.iter().enumerate() {
        let Err(error) = git::rename_branch(cwd, old, &branch, true).await else {
            continue;
        };
        for renamed in &cwds[..index] {
            if let Err(error) = git::rename_branch(renamed, &branch, old, true).await {
                eprintln!(
                    "could not name {renamed}'s branch {old} again: {}",
                    error.message()
                );
            }
        }
        return Err(rename_failed(error));
    }
    Ok(branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_name_is_free_in_every_repository() {
        let names = ["main", "t3/fix", "t3/fix-2/inner", "t3/fix-3"].map(str::to_owned);
        assert_eq!(
            free_branch_name("t3/fix", names.iter()).unwrap(),
            "t3/fix-4"
        );
        assert_eq!(
            free_branch_name("t3/fixes", names.iter()).unwrap(),
            "t3/fixes"
        );
        // Every name under `main` collides with it.
        assert!(free_branch_name("main/x", names.iter()).is_err());
    }
}
