//! `restoreMissingWorktree.ts`: a thread whose worktree or scratch folder was removed, by storage
//! cleanup or by hand, gets it back before its next turn, terminal or message.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{known, lease, paths, task_folders};
use crate::orchestration::engine::Engine;
use crate::orchestration::setup_script;
use crate::vcs::driver::{self, GitCommandError, Opts};
use crate::vcs::{git, refs, worktree, worktree_create};

/// `git worktree remove` can leave these behind without a checkout.
const LEFTOVER_WORKTREE_ENTRIES: [&str; 2] = ["node_modules", ".next"];
/// Kept in the worktree's Git admin folder: it outlasts a restart and leaves with the worktree.
const PENDING_SUBMODULES_MARK: &str = "t3-submodules-pending";

/// What a restore reads of a thread.
#[derive(Debug, Clone)]
pub struct Thread {
    pub id: String,
    pub project_id: String,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    /// Started through a link below full access, which never runs a project's own commands.
    fenced: bool,
}

#[derive(Debug, Clone)]
pub struct Recreated {
    pub project_id: String,
    pub project_root: String,
    pub worktree_path: String,
}

pub async fn read_thread(engine: &Engine, thread_id: &str) -> Option<Thread> {
    let id = thread_id.to_owned();
    let payload = engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1 AND deleted_at IS NULL",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()?;
    let payload: Value = serde_json::from_str(&payload).ok()?;
    let text = |key: &str| payload[key].as_str().map(str::to_owned);
    Some(Thread {
        id: thread_id.to_owned(),
        project_id: text("projectId")?,
        worktree_path: text("worktreePath"),
        branch: text("branch"),
        fenced: crate::mcp::tools::access::is_fenced(&payload["linkOrigin"]),
    })
}

async fn project_root(engine: &Engine, project_id: &str) -> Option<String> {
    let id = project_id.to_owned();
    engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT workspace_root FROM projection_projects
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [id],
                    |row| row.get(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
}

/// `ProjectService.workspaceScanDirectory`: a managed worktree that is gone is scanned as its
/// project's own folder.
pub async fn scan_directory(engine: &Engine, folder: &str) -> String {
    if Path::new(folder).exists() || !is_managed_worktree_path(engine, folder) {
        return folder.to_owned();
    }
    let path = folder.to_owned();
    let project = engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT json_extract(payload_json, '$.projectId')
                     FROM orchestration_v2_projection_threads
                     WHERE json_extract(payload_json, '$.worktreePath') = ?1
                       AND json_extract(payload_json, '$.branch') IS NOT NULL
                     LIMIT 1",
                    [path],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await;
    let root = match project.ok().flatten() {
        Some(project) => project_root(engine, &project).await,
        None => None,
    };
    root.unwrap_or_else(|| folder.to_owned())
}

/// `isManagedWorktreePath`: client paths are untrusted, so only `<managed folder>/<repo>/<branch>`
/// is ever recreated.
fn is_managed_worktree_path(engine: &Engine, worktree_path: &str) -> bool {
    if !paths::is_absolute(worktree_path) || paths::resolve(&[worktree_path]) != worktree_path {
        return false;
    }
    let candidate = paths::real_location(worktree_path);
    known::managed_directories(&engine.config)
        .iter()
        .map(|root| paths::real_location(root))
        .filter(|root| paths::dirname(root) != *root)
        .any(|root| {
            let relative = paths::relative(&root, &candidate);
            let segments: Vec<&str> = relative.split('/').collect();
            !paths::is_absolute(&relative)
                && segments.len() == 2
                && segments.iter().all(|s| !s.is_empty() && *s != "..")
        })
}

/// An empty folder, only directly inside the No project's own root, lets the thread run again.
async fn recreate_scratch_folder(engine: &Engine, thread: &Thread, folder: &str) {
    if paths::resolve(&[folder]) != folder || Path::new(folder).exists() {
        return;
    }
    let Some(root) = project_root(engine, &thread.project_id).await else {
        return;
    };
    let parent = paths::dirname(folder);
    if parent != paths::resolve(&[&root]) {
        return;
    }
    let scratch = paths::resolve(&[&engine.config.base_dir.to_string_lossy(), "scratch"]);
    let real = std::fs::canonicalize(&scratch)
        .map_or_else(|_| scratch.clone(), |r| r.to_string_lossy().into_owned());
    if parent != scratch && parent != real {
        return;
    }
    eprintln!(
        "recreating missing scratch folder {folder} of thread {}",
        thread.id
    );
    // Turn start reports a folder that is still missing.
    let _ = std::fs::create_dir_all(folder);
}

/// Only folders holding nothing but leftovers are cleared, never user files.
fn is_leftover_folder(worktree_path: &str) -> bool {
    let folder = Path::new(worktree_path);
    if folder.join(".git").exists() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    entries.into_iter().all(|entry| {
        entry.is_ok_and(|entry| {
            LEFTOVER_WORKTREE_ENTRIES
                .iter()
                .any(|name| entry.file_name() == *name)
                && std::fs::metadata(entry.path()).is_ok_and(|info| info.is_dir())
        })
    })
}

/// `git worktree add` accepts an empty target, so the folder itself stays.
fn clear_leftovers(worktree_path: &str) -> std::io::Result<()> {
    for entry in std::fs::read_dir(worktree_path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        } else {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// `parseGitfileTarget`.
pub fn gitfile_target(contents: &str) -> Option<&str> {
    let target = contents
        .strip_prefix("gitdir: ")?
        .trim_end_matches(['\r', '\n']);
    (!target.is_empty()).then_some(target)
}

fn submodules_mark(worktree_path: &str) -> Option<PathBuf> {
    let contents = std::fs::read_to_string(Path::new(worktree_path).join(".git")).ok()?;
    let admin = paths::resolve(&[worktree_path, gitfile_target(&contents)?]);
    Some(Path::new(&admin).join(PENDING_SUBMODULES_MARK))
}

fn record_pending_submodules(worktree_path: &str) -> Option<PathBuf> {
    let mark = submodules_mark(worktree_path)?;
    match std::fs::write(&mark, "") {
        Ok(()) => Some(mark),
        Err(error) => {
            eprintln!("could not record a worktree's pending submodules: {error}");
            None
        }
    }
}

fn pending_submodules(worktree_path: &str) -> Option<PathBuf> {
    submodules_mark(worktree_path).filter(|mark| mark.exists())
}

/// `resolvePublishedBranchRef`: the newest remote-tracking tip a push of `branch` wrote. Deleting
/// a branch also drops its push remote, so every remote is checked.
pub async fn published_branch_ref(
    cwd: &str,
    branch: &str,
) -> Result<Option<String>, GitCommandError> {
    let remotes = driver::list_remote_names(cwd, &[]).await;
    let first = [
        crate::vcs::push::configured_push_remote(cwd, branch).await,
        driver::find_primary_remote_name(cwd).await,
    ];
    let mut names: Vec<String> = Vec::new();
    for remote in first.iter().flatten().chain(&remotes) {
        if !remotes.contains(remote) {
            continue;
        }
        for name in [
            branch.to_owned(),
            crate::vcs::push::publish_branch_name(branch, remote),
        ] {
            let ref_name = format!("refs/remotes/{remote}/{name}");
            if !names.contains(&ref_name) {
                names.push(ref_name);
            }
        }
    }
    let ancestor = |older: String, newer: String| async move {
        driver::exec(
            "GitVcsDriver.resolvePublishedBranchRef.isAncestor",
            cwd,
            &["merge-base", "--is-ancestor", &older, &newer],
            Opts::lenient(),
        )
        .await
        .map(|result| result.exit_code == 0)
    };
    let mut published: Option<String> = None;
    for name in names {
        let found = driver::exec(
            "GitVcsDriver.resolvePublishedBranchRef.hasCommit",
            cwd,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{name}^{{commit}}"),
            ],
            Opts::lenient(),
        )
        .await?;
        if found.exit_code != 0 {
            continue;
        }
        let newer = match &published {
            None => true,
            Some(current) => {
                !ancestor(name.clone(), current.clone()).await?
                    && ancestor(current.clone(), name.clone()).await?
            }
        };
        if newer {
            published = Some(name);
        }
    }
    Ok(published)
}

enum Failure {
    NoBase,
    Other,
}

impl From<GitCommandError> for Failure {
    fn from(error: GitCommandError) -> Self {
        eprintln!("could not recreate a worktree: {}", error.message());
        Self::Other
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        eprintln!("could not recreate a worktree: {error}");
        Self::Other
    }
}

fn recreate_failed(worktree_path: &str, branch: &str) -> String {
    format!("Could not recreate the worktree for branch '{branch}' at {worktree_path}.")
}

impl Failure {
    fn message(&self, worktree_path: &str, branch: &str) -> String {
        match self {
            Self::NoBase => format!(
                "Could not recreate branch '{branch}' at {worktree_path}: the project workspace has no commit to start it from."
            ),
            Self::Other => recreate_failed(worktree_path, branch),
        }
    }
}

/// `resolveRecreateBase`: the ref to start from and the base to record for the branch.
async fn recreate_base(
    cwd: &str,
    remote: Option<&str>,
) -> Result<Option<(String, Option<String>)>, GitCommandError> {
    if let Some(branch) = driver::current_branch(cwd).await? {
        let name = format!("refs/heads/{branch}");
        return Ok(Some((name.clone(), Some(name))));
    }
    if let Some(remote) = remote {
        let head = format!("refs/remotes/{remote}/HEAD");
        if worktree::has_commit(cwd, &head).await? {
            // Start from the commit so the thread branch does not track the default branch.
            let commit = worktree::resolve_commit(cwd, &head).await?;
            return Ok(Some((commit, Some(head))));
        }
    }
    if worktree::has_commit(cwd, "HEAD").await? {
        return Ok(Some(("HEAD".into(), None)));
    }
    Ok(None)
}

#[derive(Default)]
struct Claim(Mutex<Option<PathBuf>>);

impl worktree_create::Progress for Claim {
    fn claimed(&self, worktree_path: &str) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            record_pending_submodules(worktree_path);
    }
}

/// `addCheckout`.
async fn add_checkout(
    engine: &Engine,
    cwd: &str,
    worktree_path: &str,
    branch: &str,
    claim: Arc<Claim>,
) -> Result<(), Failure> {
    git::prune_worktrees(cwd).await?;
    let input = if worktree::list_local_branch_names(cwd)
        .await?
        .iter()
        .any(|name| name == branch)
    {
        json!({"cwd": cwd, "refName": branch, "path": worktree_path})
    } else if let Some(pushed) = published_branch_ref(cwd, branch).await? {
        // Push keeps the tracking ref current, so recovery reads it without fetching.
        json!({"cwd": cwd, "refName": pushed, "newRefName": branch, "path": worktree_path})
    } else {
        let remote = driver::find_primary_remote_name(cwd).await;
        let Some((start, base)) = recreate_base(cwd, remote.as_deref()).await? else {
            return Err(Failure::NoBase);
        };
        json!({"cwd": cwd, "refName": start, "newRefName": branch, "baseRefName": base,
            "path": worktree_path})
    };
    let submodules = crate::vcs::project_submodules(engine, cwd).await;
    refs::create_worktree_with(&input, "", Some(claim), submodules.as_deref()).await?;
    Ok(())
}

async fn recreate(
    engine: &Engine,
    cwd: &str,
    worktree_path: &str,
    branch: &str,
) -> Result<(), Failure> {
    let claim = Arc::new(Claim::default());
    let added = add_checkout(engine, cwd, worktree_path, branch, claim.clone()).await;
    let mark = claim
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    match (added, mark) {
        (Ok(()), Some(mark)) => remove_if_present(&mark).map_err(Failure::from),
        (Ok(()), None) => Ok(()),
        (Err(failure), mark) => {
            // A failed post-checkout hook can leave the worktree before it is claimed.
            if mark.is_none() {
                record_pending_submodules(worktree_path);
            }
            Err(failure)
        }
    }
}

async fn clear_and_recreate(
    engine: &Engine,
    cwd: &str,
    worktree_path: &str,
    branch: &str,
) -> Result<(), Failure> {
    if is_leftover_folder(worktree_path) {
        clear_leftovers(worktree_path)?;
    }
    recreate(engine, cwd, worktree_path, branch).await
}

/// One checkout of a task folder, or why it cannot come back.
pub async fn recreate_checkout(
    engine: &Engine,
    cwd: &str,
    worktree_path: &str,
    branch: &str,
) -> Result<(), String> {
    eprintln!("recreating missing worktree {worktree_path} on {branch}");
    clear_and_recreate(engine, cwd, worktree_path, branch)
        .await
        .map_err(|failure| failure.message(worktree_path, branch))
}

pub async fn finish_pending_submodules(
    engine: &Engine,
    cwd: &str,
    worktree_path: &str,
) -> std::io::Result<()> {
    let Some(mark) = pending_submodules(worktree_path) else {
        return Ok(());
    };
    eprintln!("finishing an interrupted worktree checkout at {worktree_path}");
    let submodules = crate::vcs::project_submodules(engine, cwd).await;
    worktree_create::update_submodules(worktree_path, submodules.as_deref(), None).await;
    remove_if_present(&mark)
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Git keeps a checkout whose post-checkout hook failed, before setup could run in it. The next
/// restore hands it over as recreated instead of skipping it as present.
fn awaiting_setup() -> std::sync::MutexGuard<'static, HashSet<String>> {
    static AWAITING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    AWAITING
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `restoreMissingWorktree`, for a caller holding the worktree's lease: `Some` when the checkout
/// was recreated and still needs its setup.
async fn restore_checkout(engine: &Engine, thread: &Thread) -> Result<Option<Recreated>, String> {
    let Some(worktree_path) = thread.worktree_path.as_deref() else {
        return Ok(None);
    };
    let Some(branch) = thread.branch.as_deref() else {
        recreate_scratch_folder(engine, thread, worktree_path).await;
        return Ok(None);
    };
    let failed = || recreate_failed(worktree_path, branch);
    // A task folder can miss one repository's worktree while the thread's own folder is there.
    if let Ok(Some(folder)) = task_folders::find(engine, worktree_path).await {
        let asker = task_folders::Asker::linked(thread.fenced);
        return task_folders::restore(engine, &folder, branch, &asker, &failed())
            .await
            .map(|()| None);
    }
    let exists = Path::new(worktree_path).exists();
    let leftover = exists && is_leftover_folder(worktree_path);
    let pending = exists && !leftover && pending_submodules(worktree_path).is_some();
    let setup_owed = exists && !leftover && awaiting_setup().contains(worktree_path);
    if (exists && !leftover && !pending && !setup_owed)
        || !is_managed_worktree_path(engine, worktree_path)
    {
        return Ok(None);
    }
    let Some(root) = project_root(engine, &thread.project_id).await else {
        return Ok(None);
    };
    if pending {
        finish_pending_submodules(engine, &root, worktree_path)
            .await
            .map_err(|_| failed())?;
    } else if !setup_owed {
        eprintln!(
            "recreating missing worktree {worktree_path} on {branch} of thread {}",
            thread.id
        );
        if let Err(failure) = clear_and_recreate(engine, &root, worktree_path, branch).await {
            if Path::new(worktree_path).join(".git").exists() {
                awaiting_setup().insert(worktree_path.to_owned());
            }
            return Err(failure.message(worktree_path, branch));
        }
    }
    awaiting_setup().remove(worktree_path);
    Ok(Some(Recreated {
        project_id: thread.project_id.clone(),
        project_root: root,
        worktree_path: worktree_path.to_owned(),
    }))
}

/// The setup a recreated checkout still needs lives on disk and is cleared only once it succeeds,
/// so a failed, stopped or restarted setup runs again on the next turn.
fn setup_marker(engine: &Engine, worktree_path: &str) -> PathBuf {
    let hash: String = Sha256::digest(paths::resolve(&[worktree_path]).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    engine
        .config
        .state_dir
        .join("pending-worktree-setup")
        .join(hash)
}

fn mark_setup_pending(engine: &Engine, worktree_path: &str) {
    let marker = setup_marker(engine, worktree_path);
    let written = marker
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&marker, ""));
    if let Err(error) = written {
        eprintln!("failed to record pending worktree setup for {worktree_path}: {error}");
    }
}

/// `restoreLeased`: restores for a caller already holding the worktree's lease. It runs to its end
/// even when the caller goes away, so a recreated checkout never lacks its pending setup.
async fn restore_leased<L: Send + 'static>(
    engine: &Arc<Engine>,
    thread: &Thread,
    held: L,
) -> Result<(Option<Recreated>, L), String> {
    let (engine, thread) = (engine.clone(), thread.clone());
    tokio::spawn(async move {
        let recreated = restore_checkout(&engine, &thread).await?;
        if let Some(recreated) = &recreated {
            mark_setup_pending(&engine, &recreated.worktree_path);
        }
        Ok((recreated, held))
    })
    .await
    .map_err(|error| error.to_string())?
}

/// `restore`: before a message is sent to a thread.
pub async fn restore(engine: &Arc<Engine>, thread_id: &str) -> Result<(), String> {
    let Some(thread) = read_thread(engine, thread_id).await else {
        return Ok(());
    };
    let Some(path) = thread.worktree_path.clone() else {
        return Ok(());
    };
    let held = lease::exclusive(&path).await;
    restore_leased(engine, &thread, held).await.map(|_| ())
}

/// A leftover folder moved out of the way of a new checkout. Until `merge`, dropping this puts it
/// back: the provider can still refuse the rewind.
pub struct SetAside {
    worktree_path: String,
    aside: PathBuf,
    settled: bool,
}

impl SetAside {
    fn take(worktree_path: &str) -> std::io::Result<Self> {
        let parent = paths::dirname(worktree_path);
        let aside = Path::new(&parent).join(format!(".t3-replaced-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&aside)?;
        if let Err(error) = std::fs::rename(worktree_path, aside.join("folder")) {
            let _ = std::fs::remove_dir(&aside);
            return Err(error);
        }
        Ok(Self {
            worktree_path: worktree_path.to_owned(),
            aside,
            settled: false,
        })
    }

    /// Ignored files such as `.env.local` survive as in any file rewind; an entry the checkout
    /// already has stays as it is there.
    pub fn merge(mut self) {
        self.settled = true;
        let moved =
            move_missing_entries(&self.aside.join("folder"), Path::new(&self.worktree_path))
                .and_then(|()| std::fs::remove_dir_all(&self.aside));
        if let Err(error) = moved {
            self.left(&error);
        }
    }

    fn left(&self, error: &std::io::Error) {
        eprintln!(
            "Edit from here left a worktree folder set aside ({} for {}): {error}",
            self.aside.join("folder").display(),
            self.worktree_path
        );
    }
}

impl Drop for SetAside {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.worktree_path);
        let restored = std::fs::rename(self.aside.join("folder"), &self.worktree_path)
            .and_then(|()| std::fs::remove_dir_all(&self.aside));
        if let Err(error) = restored {
            self.left(&error);
        }
    }
}

fn move_missing_entries(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if !target.exists() {
            std::fs::rename(entry.path(), &target)?;
        } else if entry.file_type()?.is_dir() && std::fs::symlink_metadata(&target)?.is_dir() {
            move_missing_entries(&entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Before a rewind, for a caller holding the workspace's lease: the checkouts storage cleanup
/// removed, on the thread's branch and only where the server would have made them. A failed removal
/// can leave a folder without its checkout; only a file restore replaces that, once it is known to
/// be the thread's alone.
pub async fn for_rollback(
    engine: &Engine,
    project_id: &str,
    worktree_path: Option<&str>,
    branch: Option<&str>,
    fenced: bool,
    restore_files: bool,
) -> Result<Option<SetAside>, String> {
    let (Some(worktree_path), Some(branch)) = (worktree_path, branch) else {
        return Ok(None);
    };
    let failed = recreate_failed(worktree_path, branch);
    if let Some(folder) = task_folders::find(engine, worktree_path)
        .await
        .map_err(|error| error.to_string())?
    {
        let asker = task_folders::Asker::linked(fenced);
        return task_folders::restore(engine, &folder, branch, &asker, &failed)
            .await
            .map(|()| None);
    }
    let present = Path::new(worktree_path).exists();
    let leftover = restore_files && present && !Path::new(worktree_path).join(".git").exists();
    if (present && !leftover) || !is_managed_worktree_path(engine, worktree_path) {
        return Ok(None);
    }
    let Some(root) = project_root(engine, project_id).await else {
        return Ok(None);
    };
    let set_aside = if leftover {
        Some(SetAside::take(worktree_path).map_err(|error| error.to_string())?)
    } else {
        None
    };
    git::prune_worktrees(&root)
        .await
        .map_err(|error| error.message())?;
    let input = json!({"cwd": root, "refName": branch, "path": worktree_path});
    let submodules = crate::vcs::project_submodules(engine, &root).await;
    refs::create_worktree_with(&input, "", None, submodules.as_deref())
        .await
        .map_err(|error| error.message())?;
    Ok(set_aside)
}

fn running_setups() -> std::sync::MutexGuard<'static, HashSet<String>> {
    static RUNNING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    RUNNING
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Threads sharing a checkout run its setup once.
struct SetupClaim(String);

impl SetupClaim {
    fn take(worktree_path: &str) -> Option<Self> {
        let key = paths::resolve(&[worktree_path]);
        running_setups().insert(key.clone()).then(|| Self(key))
    }
}

impl Drop for SetupClaim {
    fn drop(&mut self) {
        running_setups().remove(&self.0);
    }
}

pub enum StartFailure {
    /// The worktree could not be recreated; `missing` when its folder is still gone.
    Recreate {
        message: String,
        missing: Option<String>,
    },
    Setup(String),
    /// The folder the turn would run in is gone, or is not a folder.
    Missing(String),
}

pub type TurnLease = Option<tokio::sync::OwnedRwLockWriteGuard<()>>;

/// Restores the thread's workspace before a turn starts there and runs a recreated checkout's
/// setup script. The lease keeps cleanup away until the turn has started.
pub async fn prepare_turn(
    engine: &Arc<Engine>,
    thread_id: &str,
) -> Result<TurnLease, StartFailure> {
    // The setup opens a terminal, which takes the lease itself, so the lease is taken again after.
    loop {
        let Some(thread) = read_thread(engine, thread_id).await else {
            return Ok(None);
        };
        let Some(path) = thread.worktree_path.clone() else {
            return Ok(None);
        };
        let held = lease::exclusive(&path).await;
        let (recreated, held) = restore_leased(engine, &thread, held)
            .await
            .map_err(|message| StartFailure::Recreate {
                message,
                missing: (!Path::new(&path).exists()).then(|| path.clone()),
            })?;
        let fresh = recreated.is_some();
        let owed = match recreated {
            Some(recreated) => Some(recreated),
            None if running_setups().contains(&paths::resolve(&[&path]))
                || !setup_marker(engine, &path).exists() =>
            {
                None
            }
            // A failed lookup leaves the marker, so setup runs on the next turn.
            None => project_root(engine, &thread.project_id)
                .await
                .map(|root| Recreated {
                    project_id: thread.project_id.clone(),
                    project_root: root,
                    worktree_path: path.clone(),
                }),
        };
        let Some(owed) = owed else {
            return Ok(Some(held));
        };
        drop(held);
        if let Some(_claim) = SetupClaim::take(&path)
            && (fresh || setup_marker(engine, &path).exists())
        {
            run_setup(engine, thread_id, &owed)
                .await
                .map_err(StartFailure::Setup)?;
            remove_if_present(&setup_marker(engine, &path))
                .map_err(|error| StartFailure::Setup(error.to_string()))?;
        }
    }
}

/// The check `ProviderSessionManager.open` makes, a live session's folder included.
pub async fn check_workspace(engine: &Engine, thread_id: &str) -> Result<(), StartFailure> {
    let id = thread_id.to_owned();
    let folder = engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT coalesce(json_extract(t.payload_json, '$.worktreePath'), p.workspace_root)
                     FROM orchestration_v2_projection_threads t
                     LEFT JOIN projection_projects p ON p.project_id = t.project_id
                     WHERE t.thread_id = ?1",
                    [id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
        .flatten();
    match folder.map(|folder| (std::fs::metadata(&folder), folder)) {
        Some((Ok(info), folder)) if !info.is_dir() => Err(StartFailure::Missing(folder)),
        Some((Err(error), folder)) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(StartFailure::Missing(folder))
        }
        _ => Ok(()),
    }
}

async fn run_setup(engine: &Engine, thread_id: &str, owed: &Recreated) -> Result<(), String> {
    let id = owed.project_id.clone();
    let scripts = engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT scripts_json FROM projection_projects WHERE project_id = ?1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .map_err(|error| error.to_string())?
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!([]));
    let settings = crate::server_config::read_settings(&engine.config.settings_path());
    let resolved = setup_script::resolve_scripts(&settings, &owed.project_id, &scripts);
    let Some(script) = setup_script::setup_script(&resolved) else {
        return Ok(());
    };
    // The sender makes the script report its exit; its lines go nowhere here.
    let (observe, _lines) = tokio::sync::mpsc::unbounded_channel();
    let mut started = setup_script::start(
        thread_id,
        &owed.project_root,
        &owed.worktree_path,
        &script,
        Some(observe),
        None,
    )
    .await?;
    if started.run_async {
        return Ok(());
    }
    match started.exit_code().await {
        None | Some(Some(0)) => Ok(()),
        Some(exit) => Err(format!(
            "Setup script exited with {} in '{}'.",
            exit.map_or("no exit code".to_owned(), |code| code.to_string()),
            owed.worktree_path
        )),
    }
}

/// `prepareTerminalLaunch`: a terminal opening inside the thread's worktree records that worktree
/// and recreates it when its folder is gone. The lease covers the worktree's root, even when the
/// terminal opens in a subfolder, and is held until the terminal has opened.
pub async fn prepare_terminal(
    engine: &Arc<Engine>,
    input: &mut Value,
) -> tokio::sync::OwnedRwLockReadGuard<()> {
    let thread = match input["threadId"].as_str() {
        Some(id) => read_thread(engine, id).await,
        None => None,
    };
    let cwd = input["cwd"].as_str().map(str::to_owned);
    let worktree = thread
        .as_ref()
        .and_then(|thread| thread.worktree_path.clone())
        .filter(|path| {
            paths::is_within_root(&paths::resolve(&[cwd.as_deref().unwrap_or(path)]), path)
        });
    let Some((thread, worktree)) = thread.zip(worktree) else {
        let folder = input["worktreePath"]
            .as_str()
            .or(cwd.as_deref())
            .unwrap_or_default()
            .to_owned();
        return lease::shared(&folder).await;
    };
    input["worktreePath"] = json!(worktree);
    let missing = |cwd: &Option<String>| {
        cwd.as_deref().is_some_and(|cwd| {
            std::fs::metadata(cwd).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
    };
    if missing(&cwd) {
        let held = lease::exclusive(&worktree).await;
        if missing(&cwd)
            && let Err(cause) = restore_leased(engine, &thread, held).await
        {
            eprintln!(
                "failed to recreate missing worktree {worktree} of thread {}: {cause}",
                thread.id
            );
        }
    }
    lease::shared(&worktree).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_leftover_folders_may_be_cleared() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_string_lossy().into_owned();
        assert!(is_leftover_folder(&path));
        std::fs::create_dir_all(root.path().join("node_modules/a")).unwrap();
        assert!(is_leftover_folder(&path));
        std::fs::write(root.path().join(".next"), "a file, not a build folder").unwrap();
        assert!(!is_leftover_folder(&path));
        std::fs::remove_file(root.path().join(".next")).unwrap();
        std::fs::write(root.path().join("notes.txt"), "mine").unwrap();
        assert!(!is_leftover_folder(&path));
        std::fs::remove_file(root.path().join("notes.txt")).unwrap();
        std::fs::write(root.path().join(".git"), "gitdir: x").unwrap();
        assert!(!is_leftover_folder(&path));
    }
}
