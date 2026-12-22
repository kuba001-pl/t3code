//! `worktreeRemoval.ts` and `worktreeContentsWorker.ts`: Git drops a worktree's metadata even when
//! it fails to delete the folder partway, leaving a folder no repository lists. So mirror Git's
//! removal checks, remove the folder whole or not at all, and only then let Git remove the metadata.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::driver::{self, GitCommandError, Opts};
use super::process::Output;
use crate::workspace::paths;
use crate::workspace::wire::platform_defect;

const INDEX_LIST_MAX_BYTES: usize = 64 * 1024 * 1024;
const STATUS_CHECK_MAX_BYTES: usize = 64 * 1024;
/// Git's own removal and the checks that mirror it share one bound.
pub const WORKTREE_REMOVE_TIMEOUT_MS: u64 = 5 * 60_000;
/// Git refuses to remove a worktree with untracked files unless forced, but its check honors
/// `status.showUntrackedFiles=no` and would delete them.
const STATUS_CONFIG: [&str; 2] = ["-c", "status.showUntrackedFiles=normal"];

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// git-annex replaces a linked worktree's `.git` file with a symlink to its admin directory.
fn annexed_admin_dir(worktree: &str) -> Option<String> {
    let target = std::fs::read_link(Path::new(worktree).join(".git")).ok()?;
    let admin = paths::resolve(&[worktree, &text(&target)]);
    let backlink = std::fs::read_to_string(Path::new(&admin).join("gitdir")).ok()?;
    let points_back = paths::dirname(&paths::resolve(&[&admin, backlink.trim()]));
    let same = std::fs::canonicalize(points_back).ok()? == std::fs::canonicalize(worktree).ok()?;
    same.then_some(admin)
}

/// Fails when `.git` cannot be read, a missing one included.
pub fn is_linked_worktree(worktree: &str) -> io::Result<bool> {
    Ok(
        std::fs::metadata(Path::new(worktree).join(".git"))?.is_file()
            || annexed_admin_dir(worktree).is_some(),
    )
}

fn move_tree(from: &Path, to: &Path) -> io::Result<()> {
    let mode = std::fs::metadata(from)?.permissions();
    // Moving back, a directory that was never removed is already there and keeps its mode.
    let created = match std::fs::create_dir(to) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error),
    };
    let mut entries = std::fs::read_dir(from)?.collect::<io::Result<Vec<_>>>()?;
    // `.git` moves last, so a worktree whose move was killed is still one.
    entries.sort_by_key(|entry| entry.file_name() == ".git");
    for entry in entries {
        let target = to.join(entry.file_name());
        // Links move as links, so nothing outside the tree is followed.
        if entry.file_type()?.is_dir() {
            move_tree(&entry.path(), &target)?;
        } else {
            std::fs::rename(entry.path(), target)?;
        }
    }
    if created {
        std::fs::set_permissions(to, mode)?;
    }
    std::fs::remove_dir(from)
}

/// Removes a worktree's folder, or leaves it as it was: every file first moves beside the
/// worktree, and a file that cannot move, or a directory a process keeps writing into, moves
/// everything back. Only a folder that is gone is deleted.
fn remove_contents(worktree: &Path) -> io::Result<()> {
    let name = worktree
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut prefix = name.to_os_string();
    prefix.push(".removing-");
    let parent = worktree
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let aside: PathBuf = loop {
        let mut name = prefix.clone();
        name.push(&uuid::Uuid::new_v4().simple().to_string()[..6]);
        let candidate = parent.join(name);
        let mut builder = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    };
    if let Err(cause) = move_tree(worktree, &aside) {
        return Err(match move_tree(&aside, worktree) {
            Ok(()) => cause,
            Err(restore) => io::Error::other(format!(
                "could not put back the files moved to '{}': {cause}; {restore}",
                aside.display()
            )),
        });
    }
    match std::fs::remove_dir_all(&aside) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Two repositories' paths can differ only in case, so the files themselves are compared.
fn same_path(left: &str, right: &str) -> bool {
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Runs the last `git worktree remove`: its arguments, then the folder it runs in.
pub trait Run {
    fn run(
        &self,
        args: &[&str],
        cwd: &str,
    ) -> impl Future<Output = Result<Output, GitCommandError>> + Send;
}

pub struct Removal<'a> {
    pub operation: &'a str,
    pub cwd: &'a str,
    pub worktree_path: &'a str,
    pub force: bool,
}

/// A kept worktree's annexed files resolve only through the symlink; a gitdir file is the
/// fallback when it cannot be recreated.
struct Annexed {
    worktree: String,
    admin: String,
}

impl Drop for Annexed {
    fn drop(&mut self) {
        if !Path::new(&self.worktree).exists() {
            return;
        }
        let git_file = Path::new(&self.worktree).join(".git");
        let _ = std::fs::remove_file(&git_file);
        if std::os::unix::fs::symlink(&self.admin, &git_file).is_err() {
            let _ = std::fs::write(&git_file, format!("gitdir: {}\n", self.admin));
        }
    }
}

/// Also returns how many arguments the last command had, for its error.
pub async fn remove_linked_worktree(
    input: Removal<'_>,
    run: &impl Run,
) -> Result<(Output, usize), GitCommandError> {
    // Deleting through a symlink would only unlink the alias and leave the checkout.
    let worktree = std::fs::canonicalize(input.worktree_path)
        .map_or_else(|_| input.worktree_path.to_owned(), |real| text(&real));
    let git_file = paths::join(&[&worktree, ".git"]);
    // Git's own refusals, worded the way it prints them.
    let refuse = |message: String| {
        GitCommandError::new(
            input.operation,
            "git worktree remove",
            input.cwd,
            format!("fatal: {message}"),
        )
    };
    let _annexed = match annexed_admin_dir(&worktree) {
        None => None,
        Some(admin) => {
            let guard = Annexed {
                worktree: worktree.clone(),
                admin,
            };
            std::fs::remove_file(&git_file)
                .and_then(|()| std::fs::write(&git_file, format!("gitdir: {}\n", guard.admin)))
                .map_err(|error| GitCommandError {
                    cause: Some(platform_defect(&error, "writeFile", "open", &git_file)),
                    ..refuse(format!("failed to replace '{git_file}'"))
                })?;
            Some(guard)
        }
    };
    let remove_args = |first: &[&'_ str]| -> Vec<String> {
        let mut args: Vec<String> = first.iter().map(|a| (*a).to_owned()).collect();
        args.extend(["worktree".to_owned(), "remove".to_owned()]);
        if input.force {
            args.push("--force".into());
        }
        args.extend(["--".to_owned(), worktree.clone()]);
        args
    };
    if !std::fs::metadata(&git_file).is_ok_and(|info| info.is_file()) {
        let args = remove_args(&STATUS_CONFIG);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = run.run(&args, input.cwd).await?;
        return Ok((output, args.len()));
    }

    let git_output = |cwd: String, args: Vec<&'static str>, env: Vec<(String, String)>| async move {
        driver::exec(
            input.operation,
            &cwd,
            &args,
            Opts {
                max_output_bytes: Some(INDEX_LIST_MAX_BYTES),
                timeout_ms: Some(WORKTREE_REMOVE_TIMEOUT_MS),
                env,
                ..Opts::default()
            },
        )
        .await
        .map(|output| output.stdout)
    };
    let line = |out: String| out.strip_suffix('\n').map_or(out.clone(), str::to_owned);
    // A registered worktree of this repository: its `.git` file names an admin directory under
    // the common `worktrees/`, whose `gitdir` points back.
    let not_a_worktree = || refuse(format!("'{worktree}' is not a working tree"));
    let admin = git_output(
        worktree.clone(),
        vec!["rev-parse", "--absolute-git-dir"],
        vec![],
    )
    .await
    .map_err(|_| not_a_worktree())?;
    let admin = paths::resolve(&[&worktree, &line(admin)]);
    // `safe.bareRepository=explicit` refuses to discover a bare repository from its own folder,
    // so the common directory comes from the worktree, and `cwd` only has to be or discover it.
    let common_args = || vec!["rev-parse", "--git-common-dir"];
    let common = git_output(worktree.clone(), common_args(), vec![]).await?;
    let common = paths::resolve(&[&worktree, &line(common)]);
    if !same_path(input.cwd, &common) {
        let from_cwd = git_output(input.cwd.to_owned(), common_args(), vec![]).await?;
        if !same_path(&paths::resolve(&[input.cwd, &line(from_cwd)]), &common) {
            return Err(not_a_worktree());
        }
    }
    // Folders, not `.git` files: a hard-linked copy of the checkout shares its `.git` file.
    let points_back = std::fs::read_to_string(Path::new(&admin).join("gitdir")).is_ok_and(|dir| {
        let backlink = paths::resolve(&[&admin, dir.trim()]);
        paths::basename(&backlink) == ".git" && same_path(&paths::dirname(&backlink), &worktree)
    });
    if !points_back
        || !same_path(
            &paths::dirname(&admin),
            &paths::join(&[&common, "worktrees"]),
        )
    {
        return Err(not_a_worktree());
    }
    // Git counts the file's existence as a lock, and one `--force` never removes a locked
    // worktree. Anything but a confirmed absence refuses.
    let lock_file = paths::join(&[&admin, "locked"]);
    match std::fs::metadata(&lock_file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(GitCommandError {
                cause: Some(platform_defect(&error, "stat", "stat", &lock_file)),
                ..refuse(format!("cannot inspect the lock of '{worktree}'"))
            });
        }
        Ok(_) => {
            let reason = std::fs::read_to_string(&lock_file).unwrap_or_default();
            let reason = reason.trim();
            return Err(refuse(if reason.is_empty() {
                "cannot remove a locked working tree;\nuse 'remove -f -f' to override or unlock first".into()
            } else {
                format!(
                    "cannot remove a locked working tree, lock reason: {reason}\nuse 'remove -f -f' to override or unlock first"
                )
            }));
        }
    }
    if !input.force {
        // Bound like Git's own check, so `core.worktree` can't point it elsewhere.
        let bound = vec![
            ("GIT_DIR".to_owned(), git_file.clone()),
            ("GIT_WORK_TREE".to_owned(), worktree.clone()),
        ];
        let submodules =
            || refuse("working trees containing submodules cannot be moved or removed".into());
        // An unreadable path counts as present, so a doubt refuses.
        let present = |path: &str| Path::new(path).try_exists().unwrap_or(true);
        if present(&paths::join(&[&admin, "modules"])) {
            return Err(submodules());
        }
        let index = git_output(
            worktree.clone(),
            vec!["ls-files", "--stage", "-z"],
            bound.clone(),
        )
        .await?;
        for entry in index.split('\0').filter(|e| e.starts_with("160000 ")) {
            let submodule = entry.split_once('\t').map_or(entry, |(_, path)| path);
            if present(&paths::join(&[&worktree, submodule, ".git"])) {
                return Err(submodules());
            }
        }
        let status = driver::exec(
            input.operation,
            &worktree,
            &[
                STATUS_CONFIG[0],
                STATUS_CONFIG[1],
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignore-submodules=none",
            ],
            Opts {
                max_output_bytes: Some(STATUS_CHECK_MAX_BYTES),
                append_truncation_marker: true,
                timeout_ms: Some(WORKTREE_REMOVE_TIMEOUT_MS),
                env: bound,
                ..Opts::default()
            },
        )
        .await?;
        if !status.stdout.is_empty() || status.stdout_truncated {
            return Err(refuse(format!(
                "'{worktree}' contains modified or untracked files, use --force to delete it"
            )));
        }
    }
    let folder = PathBuf::from(&worktree);
    let removed = tokio::task::spawn_blocking(move || remove_contents(&folder))
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)));
    if let Err(error) = removed {
        return Err(GitCommandError {
            cause: Some(serde_json::json!(error.to_string())),
            ..refuse(format!("failed to delete '{worktree}'"))
        });
    }
    // The folder is gone, so Git only drops the worktree's metadata. The caller's `cwd` may have
    // been inside it; the common Git directory survives, and is named explicitly because
    // `safe.bareRepository=explicit` refuses to discover it.
    let args = remove_args(&[&format!("--git-dir={common}")]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run.run(&args, &common).await?;
    Ok((output, args.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_folder_that_cannot_go_whole_stays_whole() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("tree");
        let stuck = tree.join("b/stuck");
        std::fs::create_dir_all(&stuck).unwrap();
        for file in ["a.txt", ".git", "b/c.txt", "b/stuck/d.txt"] {
            std::fs::write(tree.join(file), file).unwrap();
        }
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("mine.txt"), "mine").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("link")).unwrap();
        // Nothing can leave a folder without write permission.
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
        let as_root = std::fs::write(stuck.join("probe"), "").is_ok();
        if !as_root {
            assert!(remove_contents(&tree).is_err());
            for file in ["a.txt", ".git", "b/c.txt", "b/stuck/d.txt"] {
                assert_eq!(std::fs::read_to_string(tree.join(file)).unwrap(), file);
            }
            assert_eq!(std::fs::metadata(&stuck).unwrap().mode() & 0o777, 0o500);
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
        }
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
        remove_contents(&tree).unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        assert!(outside.join("mine.txt").exists());
    }
}
