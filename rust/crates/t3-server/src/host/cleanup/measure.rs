//! `measureWorktree`: how much deleting a folder frees, and whether it holds a repository that
//! deleting it would lose.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::vcs::driver::{self, Opts};
use crate::workspace::paths;

const WORKTREE_BYTES_ENTRY_LIMIT: usize = 2_000_000;
const INCOMPLETE: &str = "worktree could not be fully inspected";
const NESTED: &str = "contains a nested Git repository";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measured {
    pub bytes: Option<u64>,
    /// Why the folder has to stay.
    pub reason: Option<&'static str>,
}

const UNKNOWN: Measured = Measured {
    bytes: None,
    reason: Some(INCOMPLETE),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repositories {
    /// Only the size matters.
    Ignore,
    /// A checkout: repositories other than itself and its registered submodules count.
    Checkout,
    /// Not a checkout, so a repository at its root counts like one below it.
    PlainFolder,
}

/// Names in `strcmp` order, as Node lists them.
pub fn read_dir_sorted(directory: &Path) -> io::Result<Vec<OsString>> {
    let mut names = std::fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// pnpm imports packages by clone or reflink when its store shares a device with the worktree.
/// Those files have one link but share blocks with the store, so removing them frees almost
/// nothing. A store on another device forces real copies, which still count.
fn shared_pnpm_virtual_store(root: &Path) -> Option<PathBuf> {
    let node_modules = root.join("node_modules");
    let text = std::fs::read_to_string(node_modules.join(".modules.yaml")).ok()?;
    let manifest: Value = serde_saphyr::from_str(&text).ok()?;
    let store = manifest["storeDir"].as_str()?;
    let virtual_dir = match &manifest["virtualStoreDir"] {
        Value::Null => ".pnpm",
        dir => dir.as_str()?,
    };
    // An agent can write this manifest, and a network path names another machine.
    if paths::is_network_path(store) || paths::is_network_path(virtual_dir) {
        return None;
    }
    let virtual_store = paths::resolve(&[&node_modules.to_string_lossy(), virtual_dir]);
    let device = |path: &str| std::fs::metadata(path).ok().map(|info| info.dev());
    (device(store)? == device(&virtual_store)?).then(|| virtual_store.into())
}

/// A gitfile whose target is missing holds no repository data; an unreadable one counts. Parsed
/// and joined as Git does: only trailing CR/LF is stripped, and `..` is left to the kernel so a
/// symlinked parent resolves the same way.
fn is_dangling_gitfile(directory: &Path, name: &OsStr) -> bool {
    let path = directory.join(name);
    if !std::fs::symlink_metadata(&path).is_ok_and(|info| info.is_file()) {
        return false;
    }
    let Ok(contents) = std::fs::read(&path) else {
        return false;
    };
    let contents = String::from_utf8_lossy(&contents);
    let Some(target) = contents
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("gitdir: ")
        .filter(|target| !target.is_empty() && !paths::is_network_path(target))
    else {
        return false;
    };
    matches!(directory.join(target).try_exists(), Ok(false))
}

struct Walk {
    root: PathBuf,
    /// pnpm's shared store, left out of the size.
    skipped: Option<PathBuf>,
    inspect: bool,
    /// The checkout and its registered submodules, with their Git folders.
    repositories: HashSet<PathBuf>,
    module_stores: Vec<PathBuf>,
    /// Checkouts inspected and measured on their own; the walk skips them.
    nested: HashSet<PathBuf>,
    deadline: Option<Instant>,
}

struct Seen {
    target: PathBuf,
    bytes: u64,
    names: Vec<OsString>,
    children: Vec<OsString>,
    directories_only: bool,
}

fn directories_only(target: &Path) -> io::Result<(Vec<OsString>, Vec<OsString>)> {
    let (mut names, mut children) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(target)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            children.push(entry.file_name());
        }
        names.push(entry.file_name());
    }
    Ok((names, children))
}

impl Walk {
    /// Git status omits ignored repositories, and removing a worktree deletes them. Registered
    /// submodules have their own recursive safety checks.
    fn is_nested_repository<'a>(
        &self,
        target: &Path,
        names: impl Iterator<Item = &'a OsString>,
    ) -> bool {
        if self.repositories.contains(target)
            || self
                .module_stores
                .iter()
                .any(|store| target.starts_with(store))
        {
            return false;
        }
        let (mut git, mut head, mut objects, mut refs) = (false, false, false, false);
        for name in names.filter_map(|name| name.to_str()) {
            git |= name.eq_ignore_ascii_case(".git");
            head |= name.eq_ignore_ascii_case("head");
            objects |= name.eq_ignore_ascii_case("objects");
            refs |= name.eq_ignore_ascii_case("refs");
        }
        git || (head && objects && refs)
    }

    /// `None`: the entry is not where the walk found it.
    fn inspect(&self, target: PathBuf, bytes_exceeded: bool) -> io::Result<Option<Seen>> {
        let empty = |target| Seen {
            target,
            bytes: 0,
            names: Vec::new(),
            children: Vec::new(),
            directories_only: false,
        };
        let in_store = self
            .skipped
            .as_ref()
            .is_some_and(|store| target.starts_with(store));
        if in_store && !self.inspect {
            return Ok(Some(empty(target)));
        }
        let info = std::fs::symlink_metadata(&target)?;
        if info.is_symlink() {
            return Ok(Some(empty(target)));
        }
        if std::fs::canonicalize(&target)? != target {
            return Ok(None);
        }
        if info.is_dir() {
            if !in_store && !bytes_exceeded {
                let (names, _) = directories_only(&target)?;
                return Ok(Some(Seen {
                    children: names.clone(),
                    names,
                    ..empty(target)
                }));
            }
            // Left out of the reclaimed bytes; only its directories are walked, for repositories.
            let (names, children) = directories_only(&target)?;
            return Ok(Some(Seen {
                names,
                children,
                directories_only: true,
                ..empty(target)
            }));
        }
        // Removing a shared hardlink leaves its blocks allocated.
        let bytes = if !bytes_exceeded && info.is_file() && info.nlink() == 1 {
            info.blocks() * 512
        } else {
            0
        };
        Ok(Some(Seen {
            bytes,
            ..empty(target)
        }))
    }

    /// `None` when the deadline passes first.
    fn run(&self) -> io::Result<Option<Measured>> {
        let mut pending = vec![self.root.clone()];
        let (mut entries, mut directories) = (1usize, 1usize);
        let (mut bytes, mut bytes_exceeded) = (0u64, false);
        while !pending.is_empty() {
            if self.deadline.is_some_and(|at| Instant::now() >= at) {
                return Ok(None);
            }
            let batch = pending.split_off(pending.len().saturating_sub(8));
            let inspected = batch
                .into_iter()
                .map(|target| self.inspect(target, bytes_exceeded))
                .collect::<io::Result<Vec<_>>>()?;
            for seen in inspected {
                let Some(seen) = seen else {
                    return Ok(Some(UNKNOWN));
                };
                if self.inspect
                    && self.is_nested_repository(&seen.target, seen.names.iter())
                    && self.is_nested_repository(
                        &seen.target,
                        seen.names.iter().filter(|name| {
                            !name.eq_ignore_ascii_case(".git")
                                || !is_dangling_gitfile(&seen.target, name)
                        }),
                    )
                {
                    return Ok(Some(Measured {
                        bytes: None,
                        reason: Some(NESTED),
                    }));
                }
                let mut children = seen.children;
                if !bytes_exceeded {
                    bytes += seen.bytes;
                    entries += seen.names.len();
                    if entries > WORKTREE_BYTES_ENTRY_LIMIT {
                        bytes_exceeded = true;
                        if !self.inspect {
                            return Ok(Some(Measured {
                                bytes: None,
                                reason: None,
                            }));
                        }
                    }
                }
                if bytes_exceeded {
                    if !seen.directories_only && !children.is_empty() {
                        children = directories_only(&seen.target)?.1;
                    }
                    directories += children.len();
                    if directories > WORKTREE_BYTES_ENTRY_LIMIT {
                        return Ok(Some(UNKNOWN));
                    }
                }
                for name in children {
                    // Git and the report name files as UTF-8 text, so another name is not
                    // something the checks can vouch for.
                    if name.to_str().is_none() {
                        return Ok(Some(UNKNOWN));
                    }
                    let child = seen.target.join(name);
                    if !self.nested.contains(&child) {
                        pending.push(child);
                    }
                }
            }
        }
        Ok(Some(Measured {
            bytes: (!bytes_exceeded).then_some(bytes),
            reason: None,
        }))
    }
}

/// The populated submodules below a checkout; `None` when they cannot all be listed.
pub async fn submodule_paths(
    operation: &str,
    root: &str,
) -> Result<Option<Vec<String>>, driver::GitCommandError> {
    let listed = driver::exec(
        operation,
        root,
        &[
            "submodule",
            "foreach",
            "--recursive",
            "--quiet",
            r#"printf "%s\0" "$toplevel/$sm_path""#,
        ],
        Opts {
            max_output_bytes: Some(64 * 1024),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await?;
    if listed.stdout_truncated || listed.stderr_truncated {
        return Ok(None);
    }
    Ok(Some(
        listed
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect(),
    ))
}

async fn walk(
    path: &str,
    kind: Repositories,
    nested: &[String],
    deadline: Option<Instant>,
) -> Option<Measured> {
    let Ok(root) = std::fs::canonicalize(path) else {
        return Some(UNKNOWN);
    };
    let nested = nested.iter().map(|path| root.join(path)).collect();
    let mut repositories = HashSet::new();
    let mut module_stores = Vec::new();
    if kind == Repositories::Checkout {
        repositories.insert(root.clone());
        match root.join(".gitmodules").try_exists() {
            Ok(false) => {}
            Ok(true) => {
                let Ok(Some(submodules)) =
                    submodule_paths("StorageCleanup.nestedRepositories", &root.to_string_lossy())
                        .await
                else {
                    return Some(UNKNOWN);
                };
                for submodule in submodules {
                    let git = paths::resolve(&[&submodule, ".git"]);
                    module_stores.push(paths::join(&[&git, "modules"]).into());
                    repositories.insert(paths::resolve(&[&submodule]).into());
                    repositories.insert(git.into());
                }
            }
            Err(_) => return Some(UNKNOWN),
        }
    }
    tokio::task::spawn_blocking(move || {
        let walk = Walk {
            skipped: shared_pnpm_virtual_store(&root),
            root,
            inspect: kind != Repositories::Ignore,
            repositories,
            module_stores,
            nested,
            deadline,
        };
        walk.run().unwrap_or(Some(UNKNOWN))
    })
    .await
    .unwrap_or(Some(UNKNOWN))
}

/// Without a time limit: the entry cap bounds the walk, and a removal that timed out would repeat
/// the whole walk on every sweep without ever deleting the worktree.
pub async fn measure(path: &str, kind: Repositories) -> Measured {
    walk(path, kind, &[], None).await.unwrap_or(UNKNOWN)
}

/// `None` when it takes longer than `limit`. `nested`: paths below it to leave out.
pub async fn measure_within(
    path: &str,
    kind: Repositories,
    nested: &[String],
    limit: Duration,
) -> Option<Measured> {
    let deadline = Instant::now() + limit;
    tokio::time::timeout(limit, walk(path, kind, nested, Some(deadline)))
        .await
        .ok()
        .flatten()
}

/// `measureWorktreeBounded`: for walks under a workspace lease, which provider startup waits on.
pub async fn measure_bounded(path: &str, kind: Repositories, nested: &[String]) -> Measured {
    measure_within(path, kind, nested, Duration::from_secs(30))
        .await
        .unwrap_or(UNKNOWN)
}
