//! `TaskFolders.ts`: a thread's folder of several checkouts, its record and the project's own layout
//! commands; how one is taken down, and how it gets back what it is missing.
//! `task_folder_create` lays them out.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use rusqlite::params;
use serde_json::{Value, json};

use super::{paths, projects, worktree_restore};
use crate::host::managed_policy;
use crate::mcp::tools::access;
use crate::orchestration::engine::Engine;
use crate::orchestration::sink::read_payload;
use crate::peer::handoff::KeyedLocks;
use crate::vcs::{driver::GitCommandError, git, process, refs, worktree};

const LAYOUT_COMMAND_TIMEOUT_MS: u64 = 600_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    pub repository: String,
    pub worktree: String,
}

#[derive(Debug, Clone)]
pub struct TaskFolder {
    pub root: String,
    pub project_id: String,
    pub project_root: String,
    /// The folder this one mirrors: the deepest that holds the project and its repositories.
    pub anchor: String,
    pub project_path: String,
    pub project_is_worktree: bool,
    /// As stored, so a record written back keeps every field.
    pub(super) repositories: Vec<Value>,
}

/// `ProjectCommands`: whether the project's own code may run for whoever asked. Whether a person
/// approved the command's text, and whether policy allows it, is checked besides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectCommands {
    Permitted,
    RequestNotPermitted,
    AgentBelowFullAccess,
}

/// Who asked, for an answer read each time a command's turn comes (`ProjectCommandsNow`).
#[derive(Debug, Clone)]
pub enum Asker {
    Settled(ProjectCommands),
    /// An agent, whose thread's modes can change meanwhile. `owner` is the thread the worktree is
    /// for, whose link decides too.
    Agent {
        thread: String,
        owner: String,
    },
}

impl Asker {
    /// `projectCommandsForLink`: a link paired below full access grants T3's tools only.
    pub fn linked(fenced: bool) -> Self {
        Self::Settled(if fenced {
            ProjectCommands::RequestNotPermitted
        } else {
            ProjectCommands::Permitted
        })
    }

    pub async fn now(&self, engine: &Engine) -> ProjectCommands {
        let (thread, owner) = match self {
            Self::Settled(commands) => return *commands,
            Self::Agent { thread, owner } => (thread.clone(), owner.clone()),
        };
        let read = engine
            .read(move |connection| {
                let live = |id: &str| -> rusqlite::Result<Option<Value>> {
                    let thread = read_payload(
                        connection,
                        "orchestration_v2_projection_threads",
                        "thread_id",
                        id,
                    )?;
                    Ok(thread.filter(|thread| thread["deletedAt"].is_null()))
                };
                Ok((live(&owner)?, live(&thread)?))
            })
            .await;
        // A thread that cannot be read might be below Full access.
        match read {
            Ok((Some(owner), asker)) => {
                agent_commands(&owner["linkOrigin"], &asker.unwrap_or_default())
            }
            _ => ProjectCommands::AgentBelowFullAccess,
        }
    }
}

/// `projectCommandsForAgent`: below Full access the agent's own commands wait for a person, so the
/// project's do not run for it either. A thread recorded above the administrator's limit is not in
/// Full access here.
pub fn agent_commands(origin: &Value, thread: &Value) -> ProjectCommands {
    if access::is_fenced(origin) {
        ProjectCommands::RequestNotPermitted
    } else if thread["runtimeMode"] == "full-access"
        && thread["interactionMode"] == "default"
        && managed_policy::runtime_mode_denial("full-access").is_none()
    {
        ProjectCommands::Permitted
    } else {
        ProjectCommands::AgentBelowFullAccess
    }
}

pub(super) fn checkout(repository: &Value) -> Checkout {
    let text = |key: &str| repository[key].as_str().unwrap_or_default().to_owned();
    Checkout {
        repository: text("repositoryPath"),
        worktree: text("worktreePath"),
    }
}

impl TaskFolder {
    pub fn repositories(&self) -> Vec<Checkout> {
        self.repositories.iter().map(checkout).collect()
    }

    /// The record as clients read it.
    pub(super) fn to_wire(&self) -> Value {
        json!({
            "root": self.root,
            "projectId": self.project_id,
            "projectRoot": self.project_root,
            "anchor": self.anchor,
            "projectPath": self.project_path,
            "projectIsWorktree": self.project_is_worktree,
            "repositories": self.repositories,
        })
    }

    fn repository_paths(&self) -> Vec<String> {
        self.repositories()
            .into_iter()
            .map(|c| c.repository)
            .collect()
    }

    /// The project folder's own checkout, when it is one and not a folder of links.
    pub fn project_checkout(&self) -> Option<Checkout> {
        self.project_is_worktree.then(|| Checkout {
            repository: self.project_root.clone(),
            worktree: self.project_path.clone(),
        })
    }
}

/// `TaskFolderStore.findContaining`.
pub async fn find(engine: &Engine, path: &str) -> rusqlite::Result<Option<TaskFolder>> {
    let path = path.to_owned();
    let row = engine
        .read(move |connection| projects::find_task_folder(connection, &path))
        .await?;
    Ok(row.map(|row| {
        let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
        TaskFolder {
            root: text("root"),
            project_id: text("projectId"),
            project_root: text("projectRoot"),
            anchor: text("anchor"),
            project_path: text("projectPath"),
            project_is_worktree: row["projectIsWorktree"] == true,
            repositories: row["repositories"].as_array().cloned().unwrap_or_default(),
        }
    }))
}

/// `TaskFolderStore.put`.
pub(super) async fn put(engine: &Engine, folder: &TaskFolder) -> rusqlite::Result<()> {
    let real_root = paths::real_location(&folder.root);
    let repositories = Value::from(folder.repositories.as_slice()).to_string();
    let folder = folder.clone();
    engine
        .write_raw(move |connection| {
            connection.execute(
                "INSERT INTO task_folders (
                   root, real_root, project_id, project_root, anchor, project_path,
                   project_is_worktree, repositories_json, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (root) DO UPDATE SET
                   real_root = excluded.real_root,
                   project_path = excluded.project_path,
                   project_is_worktree = excluded.project_is_worktree,
                   repositories_json = excluded.repositories_json",
                params![
                    folder.root,
                    real_root,
                    folder.project_id,
                    folder.project_root,
                    folder.anchor,
                    folder.project_path,
                    folder.project_is_worktree,
                    repositories,
                    crate::time::now_iso()
                ],
            )?;
            Ok(((), None))
        })
        .await
}

async fn forget(engine: &Engine, root: &str) -> rusqlite::Result<()> {
    let root = root.to_owned();
    engine
        .write_raw(move |connection| {
            connection.execute("DELETE FROM task_folders WHERE root = ?1", [root])?;
            Ok(((), None))
        })
        .await
}

/// `isRepository`: tools can leave just `.git/info/exclude`, which Git takes for nothing.
pub(super) fn is_repository(folder: &str) -> bool {
    let entry = Path::new(folder).join(".git");
    std::fs::metadata(&entry).is_ok_and(|info| !info.is_dir() || entry.join("HEAD").exists())
}

fn depth(path: &str) -> usize {
    paths::resolve(&[path]).split('/').count()
}

/// Folders whose creation ended before the project's layout command started, while their record is
/// still there: a later removal has nothing of the project's to tear down either.
pub(super) fn never_laid_out() -> MutexGuard<'static, HashSet<String>> {
    static ROOTS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    ROOTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `layoutCommand`: the project's own command as its file holds it now, or why it stays unrun,
/// worded to end a sentence about the command. `None` when the project declares none.
pub(super) async fn layout_command(
    engine: &Engine,
    project_id: &str,
    project_root: &str,
    kind: &'static str,
    asker: &Asker,
) -> Option<Result<String, String>> {
    let layout = projects::worktree_layout(project_root)?;
    let command = match kind {
        "create" => layout.create,
        _ => layout.remove?,
    };
    match asker.now(engine).await {
        ProjectCommands::Permitted => {}
        ProjectCommands::RequestNotPermitted => {
            return Some(Err("which this request is not permitted to run.".to_owned()));
        }
        ProjectCommands::AgentBelowFullAccess => {
            let advice = match managed_policy::runtime_mode_denial("full-access") {
                None => "Switch the calling thread to Full access, or start the worktree thread yourself.".to_owned(),
                Some(limit) => format!("{limit} Start the worktree thread yourself."),
            };
            return Some(Err(format!(
                "which an agent can only have run from a thread in Full access. {advice}"
            )));
        }
    }
    if let Some(denial) = managed_policy::capability_denial("worktreeLayoutCommands") {
        return Some(Err(format!("and {denial}")));
    }
    let (project, wanted) = (project_id.to_owned(), command.clone());
    let approved = engine
        .read(move |connection| {
            projects::layout_command_approved(connection, &project, kind, &wanted)
        })
        .await
        // An approval that cannot be read is not one.
        .unwrap_or_else(|error| {
            eprintln!("could not read the worktree layout command approvals: {error}");
            false
        });
    if !approved {
        return Some(Err(
            "which nobody has approved as it is written now. Review and approve it in the web or desktop app, under Worktree layout in the project's settings or when starting a worktree thread there."
                .into(),
        ));
    }
    Some(Ok(command))
}

/// `layoutRefusedDetail`.
pub(super) fn layout_refused(refusal: &str) -> String {
    format!(
        "This project lays out its worktrees with its own command (worktreeLayout in t3.json), {refusal}"
    )
}

pub(super) struct LayoutRun<'a> {
    pub kind: &'static str,
    pub command: &'a str,
    pub asker: &'a Asker,
    pub branch: &'a str,
    pub base: &'a str,
    pub repositories: Vec<String>,
}

/// `runLayoutCommand`. The commands share the project folder and its workspace files, so one runs
/// at a time per project. `in_its_turn` is asked once the turn comes, which can take minutes: it
/// answers `None` when the command is no longer wanted, else what `started` notes right before
/// the command starts.
pub(super) async fn run_layout_command<T>(
    engine: &Engine,
    folder: &TaskFolder,
    run: LayoutRun<'_>,
    in_its_turn: impl Future<Output = Result<Option<T>, String>>,
    started: impl FnOnce(T),
) -> Result<(), String> {
    static LOCKS: LazyLock<KeyedLocks> = LazyLock::new(KeyedLocks::default);
    let lock = LOCKS.get(&folder.project_root);
    let _turn = lock.lock().await;
    let Some(note) = in_its_turn.await? else {
        return Ok(());
    };
    // Only the text that passes now is run.
    let now = layout_command(
        engine,
        &folder.project_id,
        &folder.project_root,
        run.kind,
        run.asker,
    )
    .await;
    match now {
        Some(Ok(now)) if now == run.command => {}
        Some(Err(refusal)) => return Err(layout_refused(&refusal)),
        _ => {
            return Err(layout_refused(
                "which changed while this request waited for its turn. Try again.",
            ));
        }
    }
    started(note);
    let env = [
        ("T3_PROJECT_ROOT", folder.project_root.as_str()),
        ("T3_WORKTREE_ROOT", &folder.root),
        ("T3_WORKTREE_PROJECT_PATH", &folder.project_path),
        ("T3_WORKTREE_BRANCH", run.branch),
        ("T3_WORKTREE_BASE", run.base),
        ("T3_WORKTREE_REPOSITORIES", &run.repositories.join("\n")),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()));
    process::run(process::Run {
        operation: "TaskFolders.worktreeLayout",
        command: "sh",
        args: vec!["-c".into(), run.command.to_owned()],
        cwd: &folder.project_root,
        env: env.into(),
        unset_env: &process::REPOSITORY_SELECTORS,
        timeout_ms: Some(LAYOUT_COMMAND_TIMEOUT_MS),
        ..process::Run::default()
    })
    .await
    .map(|_| ())
    .map_err(|error| {
        let detail = error.fields["detail"].as_str().unwrap_or(&error.message);
        format!("The project's worktree layout command failed: {detail}")
    })
}

fn log_layout(folder: &TaskFolder, kind: &str, outcome: &str) {
    eprintln!(
        "worktree layout {kind} command for {}: {outcome}",
        folder.root
    );
}

fn read_names(folder: &str) -> std::io::Result<Vec<String>> {
    std::fs::read_dir(folder)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// Unlinks links and removes the folders that leaves empty; files and checkouts stay.
fn remove_links(target: &str) -> std::io::Result<bool> {
    let path = Path::new(target);
    if path.is_symlink() {
        std::fs::remove_file(path)?;
        return Ok(true);
    }
    if !path.exists() {
        return Ok(true);
    }
    if !path.is_dir() || is_repository(target) {
        return Ok(false);
    }
    let mut empty = true;
    for name in read_names(target)? {
        empty &= remove_links(&paths::join(&[target, &name]))?;
    }
    if !empty {
        return Ok(false);
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `remove_links` would leave nothing: only links and folders of links are inside.
fn holds_only_links(target: &str) -> std::io::Result<bool> {
    let path = Path::new(target);
    if path.is_symlink() || !path.exists() {
        return Ok(true);
    }
    if !path.is_dir() || is_repository(target) {
        return Ok(false);
    }
    for name in read_names(target)? {
        if !holds_only_links(&paths::join(&[target, &name]))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Stands in for a folder that is not a repository: every entry links to the original, except the
/// folders that lead to a tracked repository, which are real so a worktree can sit in them.
pub(super) fn link_folder(source: &str, target: &str, tracked: &[String]) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for name in read_names(source)? {
        let entry = paths::join(&[source, &name]);
        let link = paths::join(&[target, &name]);
        if name == ".git" || tracked.contains(&entry) || Path::new(&link).exists() {
            continue;
        }
        if tracked
            .iter()
            .any(|path| paths::is_within_root(path, &entry))
        {
            link_folder(&entry, &link, tracked)?;
        } else {
            std::os::unix::fs::symlink(&entry, &link)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Whether the project's own command may take the whole folder down.
    Teardown,
    /// Right before the checkout goes; what Git does not track may be deleted here.
    Remove,
}

pub struct Verdict {
    pub keep: Option<String>,
    pub force: bool,
}

/// The caller's say on each checkout.
pub trait Inspect: Sync {
    fn inspect(&self, checkout: &Checkout, phase: Phase) -> impl Future<Output = Verdict> + Send;
}

/// Every checkout goes, forced or as far as Git lets it.
pub struct Unasked {
    pub force: bool,
}

impl Inspect for Unasked {
    async fn inspect(&self, _checkout: &Checkout, _phase: Phase) -> Verdict {
        Verdict {
            keep: None,
            force: self.force,
        }
    }
}

pub struct Removing<'a> {
    /// The record goes with the folder; otherwise it stays for `restore`.
    pub forget: bool,
    pub asker: &'a Asker,
    /// Files the thread wrote beside the checkouts go too.
    pub leftovers: bool,
    pub delete_branch: Option<&'a str>,
    /// Repositories whose `delete_branch` is not this folder's to delete.
    pub keep_branch_in: HashSet<String>,
}

#[derive(Debug, Default)]
pub struct Removal {
    pub removed: Vec<String>,
    /// What stays, and why.
    pub kept: Vec<(String, String)>,
}

impl Removal {
    fn holds_kept(&self, folder: &str) -> bool {
        self.kept
            .iter()
            .any(|(path, _)| paths::is_within_root(path, folder))
    }

    /// Whether the checkout is gone.
    async fn take(
        &mut self,
        checkout: &Checkout,
        removing: &Removing<'_>,
        laid_out: bool,
        inspect: &impl Inspect,
    ) -> bool {
        if !Path::new(&checkout.worktree).exists() {
            // Before layout, a missing checkout is one Git never made. A prune then could delete a
            // concurrent `git worktree add`'s folder before Git locks it.
            if laid_out && let Err(error) = git::prune_worktrees(&checkout.repository).await {
                eprintln!("could not prune worktrees: {}", error.message());
            }
            return true;
        }
        let branch = removing
            .delete_branch
            .filter(|_| !removing.keep_branch_in.contains(&checkout.repository));
        let verdict = inspect.inspect(checkout, Phase::Remove).await;
        let kept = match verdict.keep {
            Some(reason) => Some(reason),
            None => remove_checkout(checkout, verdict.force, branch)
                .await
                .err()
                .map(|error: GitCommandError| error.detail),
        };
        match kept {
            Some(reason) => {
                self.kept.push((checkout.worktree.clone(), reason));
                false
            }
            None => {
                self.removed.push(checkout.worktree.clone());
                true
            }
        }
    }
}

/// `removeCheckout`.
pub(super) async fn remove_checkout(
    checkout: &Checkout,
    force: bool,
    delete_branch: Option<&str>,
) -> Result<(), GitCommandError> {
    refs::remove_worktree(&checkout.repository, &checkout.worktree, force).await?;
    if let Some(branch) = delete_branch
        && let Err(error) = worktree::delete_local_branch(&checkout.repository, branch, true).await
    {
        eprintln!("could not delete branch {branch}: {}", error.message());
    }
    Ok(())
}

const KEEPS_ANOTHER: &str = "holds a repository that was kept";
const HAS_FILES: &str = "has files that exist only in this folder";

/// `remove`, for a caller holding the workspace's lease.
pub async fn remove(
    engine: &Engine,
    folder: &TaskFolder,
    removing: &Removing<'_>,
    inspect: &impl Inspect,
) -> rusqlite::Result<Removal> {
    let laid_out = !never_laid_out().contains(&folder.root);
    let repositories = folder.repositories();
    let layout = if laid_out {
        let (id, root) = (&folder.project_id, &folder.project_root);
        layout_command(engine, id, root, "remove", removing.asker).await
    } else {
        None
    };
    match layout {
        None => {}
        Some(Err(reason)) => log_layout(folder, "remove", &format!("left out, {reason}")),
        // The command cannot be told which checkouts to keep, so it runs only when all may go.
        Some(Ok(command)) => {
            let all_go = async || {
                for checkout in repositories
                    .iter()
                    .cloned()
                    .chain(folder.project_checkout())
                {
                    if Path::new(&checkout.worktree).exists()
                        && inspect
                            .inspect(&checkout, Phase::Teardown)
                            .await
                            .keep
                            .is_some()
                    {
                        return false;
                    }
                }
                true
            };
            if all_go().await {
                let run = LayoutRun {
                    kind: "remove",
                    command: &command,
                    asker: removing.asker,
                    branch: removing.delete_branch.unwrap_or_default(),
                    base: "",
                    repositories: folder.repository_paths(),
                };
                let wanted = async { Ok(all_go().await.then_some(())) };
                if let Err(error) = run_layout_command(engine, folder, run, wanted, |()| {}).await {
                    log_layout(folder, "remove", &error);
                }
            }
        }
    }
    let mut removal = Removal::default();
    let mut remaining = folder.clone();
    let mut deepest = repositories.clone();
    deepest.sort_by_key(|checkout| Reverse(depth(&checkout.worktree)));
    let drop_within = |remaining: &mut TaskFolder, worktree: &str| {
        remaining
            .repositories
            .retain(|entry| !paths::is_within_root(&checkout(entry).worktree, worktree));
    };
    // Children first: a worktree nested in another must go before the one that holds it.
    for checkout in &deepest {
        if removal.holds_kept(&checkout.worktree) {
            let entry = (checkout.worktree.clone(), KEEPS_ANOTHER.to_owned());
            removal.kept.push(entry);
            continue;
        }
        if !removal.take(checkout, removing, laid_out, inspect).await {
            continue;
        }
        // A checkout held by another stays recorded until that one goes: the holder's next check
        // reads the missing gitlink as this folder's own, not as an uncommitted change.
        let held = repositories
            .iter()
            .map(|other| &other.worktree)
            .chain(folder.project_is_worktree.then_some(&folder.project_path))
            .any(|holder| {
                *holder != checkout.worktree && paths::is_within_root(&checkout.worktree, holder)
            });
        if held {
            continue;
        }
        drop_within(&mut remaining, &checkout.worktree);
        // After each one, so a crash leaves a record that matches the disk.
        if removing.forget {
            put(engine, &remaining).await?;
        }
    }
    let project_path = &folder.project_path;
    let holds_kept = removal.holds_kept(project_path);
    match folder.project_checkout() {
        Some(_) if holds_kept => {
            if Path::new(project_path).exists() {
                let entry = (project_path.clone(), KEEPS_ANOTHER.to_owned());
                removal.kept.push(entry);
            }
        }
        Some(project) => {
            if removal.take(&project, removing, laid_out, inspect).await
                && !remaining.repositories.is_empty()
            {
                drop_within(&mut remaining, project_path);
                if removing.forget {
                    put(engine, &remaining).await?;
                }
            }
        }
        None if holds_kept => {}
        // A folder that stays keeps its links: restoring relinks only a folder that is gone.
        None => {
            let gone = holds_only_links(project_path)
                .and_then(|only| Ok(only && remove_links(project_path)?))
                .unwrap_or(false)
                || removing.leftovers && remove_all(project_path);
            if gone {
                removal.removed.push(project_path.clone());
            } else {
                let entry = (project_path.clone(), HAS_FILES.to_owned());
                removal.kept.push(entry);
            }
        }
    }
    if removal.kept.is_empty() {
        let gone = remove_links(&folder.root).unwrap_or(false)
            || removing.leftovers && remove_all(&folder.root);
        if !gone {
            let entry = (folder.root.clone(), HAS_FILES.to_owned());
            removal.kept.push(entry);
        } else if removing.forget {
            forget(engine, &folder.root).await?;
            never_laid_out().remove(&folder.root);
        }
    }
    Ok(removal)
}

fn remove_all(path: &str) -> bool {
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

pub(super) fn real(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_owned(),
        |real| real.to_string_lossy().into_owned(),
    )
}

/// Where a folder's `.git` file points; `None` when `.git` is a directory or absent.
fn git_dir_pointer(folder: &str) -> Option<String> {
    let pointer = std::fs::read_to_string(Path::new(folder).join(".git")).ok()?;
    let target = worktree_restore::gitfile_target(&pointer)?;
    Some(paths::resolve(&[&real(folder), target]))
}

/// A repository that is itself a linked worktree registers worktrees under the Git folder it
/// shares.
fn common_git_dir(repository: &str) -> String {
    let Some(git_dir) = git_dir_pointer(repository) else {
        return paths::join(&[repository, ".git"]);
    };
    let common = std::fs::read_to_string(Path::new(&git_dir).join("commondir")).unwrap_or_default();
    match common.trim() {
        "" => git_dir,
        common => paths::resolve(&[&git_dir, common]),
    }
}

/// `linkedGitDir`: whether the checkout is a worktree its repository registered at this path. Git
/// registers one path per worktree, so a copy elsewhere points at the same registration.
pub(super) fn is_own_worktree(checkout: &Checkout) -> bool {
    let Some(resolved) = git_dir_pointer(&checkout.worktree) else {
        return false;
    };
    let real_resolved = real(&resolved);
    let registry = paths::join(&[&real(&common_git_dir(&checkout.repository)), "worktrees"]);
    if !paths::is_within_root(&real_resolved, &registry) {
        return false;
    }
    let registered =
        std::fs::read_to_string(Path::new(&resolved).join("gitdir")).unwrap_or_default();
    let registered = registered.trim();
    !registered.is_empty()
        && real(&paths::dirname(&paths::resolve(&[
            &real_resolved,
            registered,
        ]))) == real(&checkout.worktree)
}

pub(super) async fn read_project(engine: &Engine, id: &str) -> Option<Value> {
    let shells = engine
        .read(crate::orchestration::shell::read_project_shells)
        .await
        .ok()?;
    shells.into_iter().find(|project| project["id"] == id)
}

/// `restore`, for a caller holding the workspace's lease: the message to refuse the turn with when
/// a checkout cannot come back. `failed` words a failure of the folder as a whole.
pub async fn restore(
    engine: &Engine,
    folder: &TaskFolder,
    branch: &str,
    asker: &Asker,
    failed: &str,
) -> Result<(), String> {
    let fail = |error: String| {
        eprintln!("could not restore task folder {}: {error}", folder.root);
        failed.to_owned()
    };
    let mut folder = folder.clone();
    leave_out_clones(engine, &mut folder).await.map_err(fail)?;
    let exists = |path: &str| Path::new(path).exists();
    let missing =
        !exists(&folder.project_path) || folder.repositories().iter().any(|r| !exists(&r.worktree));
    if missing {
        // What is still missing after the project's own command comes back as a plain checkout.
        let (id, root) = (&folder.project_id, &folder.project_root);
        match layout_command(engine, id, root, "create", asker).await {
            None => {}
            Some(Err(reason)) => {
                log_layout(&folder, "create", &format!("left out, {reason}"));
            }
            Some(Ok(command)) => {
                std::fs::create_dir_all(&folder.root).map_err(|error| fail(error.to_string()))?;
                let run = LayoutRun {
                    kind: "create",
                    command: &command,
                    asker,
                    branch,
                    base: "",
                    repositories: folder.repository_paths(),
                };
                let wanted = std::future::ready(Ok(Some(())));
                if let Err(error) = run_layout_command(engine, &folder, run, wanted, |()| {}).await
                {
                    log_layout(&folder, "create", &error);
                }
            }
        }
    }
    let recreate_missing = async |checkout: &Checkout| {
        if is_repository(&checkout.worktree) {
            // Another checkout in its place is not the thread's: resuming there would work on it.
            if is_own_worktree(checkout) {
                return Ok(());
            }
            let place = if paths::is_within_root(&checkout.worktree, &folder.project_path) {
                paths::relative(&folder.project_path, &checkout.worktree)
            } else {
                checkout.worktree.clone()
            };
            let place = if place.is_empty() {
                "The thread's folder".to_owned()
            } else {
                format!("The {place} folder")
            };
            return Err(format!(
                "{place} holds a separate checkout instead of the thread's worktree. Move it away and try again."
            ));
        }
        // A parent it cannot make fails the checkout too, which names the path it was for.
        let _ = std::fs::create_dir_all(paths::dirname(&checkout.worktree));
        worktree_restore::recreate_checkout(
            engine,
            &checkout.repository,
            &checkout.worktree,
            branch,
        )
        .await
    };
    let mut repositories = folder.repositories();
    match folder.project_checkout() {
        Some(project) => recreate_missing(&project).await?,
        None if exists(&folder.project_path) => {}
        None => {
            let project = read_project(engine, &folder.project_id)
                .await
                .ok_or_else(|| fail(format!("Project {} was not found.", folder.project_id)))?;
            // A recorded repository the project no longer tracks still gets its worktree, never a
            // link.
            let tracked: Vec<String> = projects::project_folders(&project)
                .iter()
                .filter_map(|tracked| tracked["path"].as_str())
                .map(|path| paths::resolve(&[path]))
                .filter(|path| is_repository(path))
                .chain(repositories.iter().map(|r| r.repository.clone()))
                .collect();
            link_folder(&folder.project_root, &folder.project_path, &tracked)
                .map_err(|error| fail(error.to_string()))?;
        }
    }
    repositories.sort_by_key(|checkout| depth(&checkout.worktree));
    for checkout in &repositories {
        recreate_missing(checkout).await?;
    }
    for checkout in folder.project_checkout().iter().chain(&repositories) {
        worktree_restore::finish_pending_submodules(
            engine,
            &checkout.repository,
            &checkout.worktree,
        )
        .await
        .map_err(|error| fail(error.to_string()))?;
    }
    Ok(())
}

/// A package manager may replace an excluded dependency's worktree with its own clone. The thread
/// resumes without it instead of refusing the clone, unless the project tracks it by hand.
async fn leave_out_clones(engine: &Engine, folder: &mut TaskFolder) -> Result<(), String> {
    let ignored = projects::ignored_repositories(&folder.project_root);
    let cloned: Vec<String> = folder
        .repositories()
        .into_iter()
        .filter(|checkout| {
            ignored
                .iter()
                .any(|root| paths::is_within_root(&checkout.repository, root))
                && paths::is_within_root(&checkout.repository, &folder.project_root)
                && paths::is_within_root(&checkout.worktree, &folder.project_path)
                && std::fs::symlink_metadata(Path::new(&checkout.worktree).join(".git"))
                    .is_ok_and(|info| info.is_dir())
        })
        .map(|checkout| checkout.repository)
        .collect();
    if cloned.is_empty() {
        return Ok(());
    }
    let project = read_project(engine, &folder.project_id)
        .await
        .ok_or_else(|| format!("Project {} was not found.", folder.project_id))?;
    let by_hand: Vec<String> = project["trackedFolders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tracked| tracked["discovered"] != true)
        .filter_map(|tracked| tracked["path"].as_str())
        .map(|path| paths::resolve(&[path]))
        .collect();
    let before = folder.repositories.len();
    folder.repositories.retain(|entry| {
        let repository = checkout(entry).repository;
        !cloned.contains(&repository) || by_hand.contains(&paths::resolve(&[&repository]))
    });
    if folder.repositories.len() == before {
        return Ok(());
    }
    put(engine, folder).await.map_err(|error| error.to_string())
}
