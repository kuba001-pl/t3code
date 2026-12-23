//! `HandoffGit.pack`: a thread's git work as one bundle. It holds the commits no remote has plus a
//! snapshot commit of the working tree, taken through a private index, so the checkout, its
//! branch and what the user staged stay as they were.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use futures_util::future::BoxFuture;
use indexmap::IndexMap;

use super::git::{
    self, Configs, Declaration, Env, GitError, NO_HOOKS_ARGS, Opts, Result, fail, git, handoff_ref,
    io_step, ok, out, out_path, records,
};

/// A bundle larger than one upload can carry is refused; push the branch first.
pub const MAX_BUNDLE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_SUBAGENT_BRANCHES: usize = 500;
pub const MAX_SUBMODULE_DEPTH: usize = 16;

const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "T3 Code"),
    ("GIT_AUTHOR_EMAIL", "t3code@users.noreply.github.com"),
    ("GIT_COMMITTER_NAME", "T3 Code"),
    ("GIT_COMMITTER_EMAIL", "t3code@users.noreply.github.com"),
];

const STATUS_ARGS: [&str; 8] = [
    "--no-optional-locks",
    "-c",
    // A stash header is not a change in the working tree.
    "status.showStash=false",
    "status",
    "--porcelain=v2",
    "-z",
    "--ignore-submodules=none",
    "--untracked-files=normal",
];

/// A repository the thread works in besides the packed one.
pub struct Folder {
    pub path: String,
    pub name: String,
}

/// A subagent's checkout to carry along, or (without `cwd`) a branch an earlier move brought.
#[derive(Clone)]
pub struct Asked {
    pub branch: String,
    pub cwd: Option<String>,
}

/// What the bundle holds of one asked checkout: nothing (`commit` unset) when the remote or the
/// thread has it, or when `left` says why it stays behind.
#[derive(Clone)]
pub struct Extra {
    pub branch: String,
    pub cwd: Option<String>,
    pub commit: Option<String>,
    pub uncommitted: bool,
    /// Work outside the thread's own history that the peer can fetch from the remote.
    pub pushed_commit: Option<String>,
    pub separate_index: bool,
    pub lfs: bool,
    pub left: Option<String>,
}

impl Extra {
    fn nothing(asked: &Asked) -> Self {
        Self {
            branch: asked.branch.clone(),
            cwd: asked.cwd.clone(),
            commit: None,
            uncommitted: false,
            pushed_commit: None,
            separate_index: false,
            lfs: false,
            left: None,
        }
    }

    fn left(asked: &Asked, reason: impl Into<String>) -> Self {
        Self {
            left: Some(reason.into()),
            ..Self::nothing(asked)
        }
    }
}

pub struct Package {
    pub bundle_path: String,
    pub bundle_bytes: u64,
    /// Unset for a detached checkout.
    pub branch: Option<String>,
    pub tip: String,
    pub snapshot: String,
    pub lfs: bool,
    pub extras: Vec<Extra>,
}

/// Whether `cwd` is a git checkout with a commit, which a move needs.
pub async fn can_pack(cwd: &str) -> bool {
    ok(cwd, &["rev-parse", "--verify", "HEAD"])
        .await
        .unwrap_or(false)
}

/// Args with the no-hooks switches in front.
fn quiet<'a>(args: &[&'a str]) -> Vec<&'a str> {
    NO_HOOKS_ARGS.iter().chain(args).copied().collect()
}

fn with_env(env: &Env) -> Opts<'_> {
    Opts {
        env,
        ..Opts::default()
    }
}

struct Checkout {
    index: String,
    working: String,
}

/// `requireLfsOnRemote`: whether `trees` hold Git LFS pointers. Refuses ones the peer could not
/// download, or whose files a pull there would put back at another path.
async fn require_lfs_on_remote(
    top_level: &str,
    tip: &str,
    remote: Option<&str>,
    trees: &[&str],
    checkout: Option<Checkout>,
) -> Result<bool> {
    let mut pointers = HashSet::new();
    for tree in trees.iter().collect::<indexmap::IndexSet<_>>() {
        pointers.extend(git::lfs_pointers(top_level, tree).await?);
    }
    if pointers.is_empty() {
        return Ok(false);
    }
    let mut unstaged = false;
    if let Some(checkout) = checkout.filter(|c| c.index != c.working) {
        let args = [
            "diff-tree",
            "-r",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "-z",
            &checkout.index,
            &checkout.working,
        ];
        let changes = records(top_level, &args, &[]).await?;
        unstaged = changes.iter().step_by(2).any(|header| {
            let mut fields = header.split(' ').skip(2);
            let (before, after) = (
                fields.next().unwrap_or_default(),
                fields.next().unwrap_or_default(),
            );
            before != after && (pointers.contains(before) || pointers.contains(after))
        });
    }
    if let Some(remote) = remote {
        let remotes = format!("--remotes={remote}");
        let mut bases = Vec::new();
        let mut pushed = true;
        git::rev_list(top_level, &["--boundary", tip, "--not", &remotes], |line| {
            pushed = false;
            if let Some(base) = line.strip_prefix('-') {
                bases.push(base.to_owned());
            }
        })
        .await?;
        if pushed {
            bases.push(tip.to_owned());
        }
        for base in bases {
            if pointers.is_empty() {
                break;
            }
            let args = [
                "ls-tree",
                "-r",
                "-z",
                "--full-tree",
                "--format=%(objectname)",
                &base,
            ];
            for blob in records(top_level, &args, &[]).await? {
                pointers.remove(&blob);
            }
        }
        // A restored file can be absent from every boundary tree but still in remote history.
        if !pointers.is_empty() {
            let args = ["--objects", "--no-object-names", &remotes];
            git::rev_list(top_level, &args, |oid| {
                pointers.remove(oid);
            })
            .await?;
        }
    }
    if !pointers.is_empty() {
        return fail(
            "Git LFS files changed here are not on the remote yet. Commit and push them, then move again.",
        );
    }
    if unstaged {
        return fail(
            "Stage the changes to Git LFS files before moving, so git lfs pull preserves the same files there.",
        );
    }
    Ok(true)
}

/// Unreadable counts as holding something.
fn has_files(dir: &str) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// `verifyTreeGitlinks`: every submodule of a tree is clean and pushed, or empty.
fn verify_gitlinks<'a>(
    dir: &'a str,
    gitlinks: &'a IndexMap<String, String>,
    declared: &'a IndexMap<String, Declaration>,
    tip_gitlinks: Option<&'a IndexMap<String, String>>,
    prefix: &'a str,
    depth: usize,
) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        for (path, sha) in gitlinks {
            let sub_dir = format!("{dir}/{path}");
            let display = if prefix.is_empty() {
                path.clone()
            } else {
                format!("{prefix}/{path}")
            };
            let has_git = Path::new(&sub_dir)
                .join(".git")
                .try_exists()
                .unwrap_or(true);
            match declared.get(path) {
                None => {
                    if has_git || tip_gitlinks.is_some_and(|tip| tip.get(path) != Some(sha)) {
                        return fail(format!(
                            "{display} is an embedded git repository without a .gitmodules entry. Remove it or add it as a submodule, then move again."
                        ));
                    }
                }
                Some(declaration) => {
                    declaration.valid_url()?;
                    if has_git {
                        let expected = prefix.is_empty().then_some(sha.as_str());
                        verify_clean_submodule(&sub_dir, &display, expected, depth).await?;
                        continue;
                    }
                }
            }
            if has_files(&sub_dir) {
                return fail(format!(
                    "Submodule {display} is not initialized but contains files that would be left behind. Remove or move them, then move again."
                ));
            }
        }
        Ok(())
    })
}

async fn verify_clean_submodule(
    dir: &str,
    display: &str,
    expected: Option<&str>,
    depth: usize,
) -> Result<()> {
    if depth > MAX_SUBMODULE_DEPTH {
        return fail(format!(
            "Submodule nesting at {display} is too deep to move."
        ));
    }
    if let Some(expected) = expected {
        let head = git(dir, &["rev-parse", "--verify", "HEAD"], Opts::lenient()).await?;
        if head.exit_code != 0 || head.stdout.trim() != expected {
            return fail(format!(
                "Submodule {display} changed while preparing the move. Try moving again."
            ));
        }
    }
    git::require_no_lfs(dir, "HEAD").await?;
    let nested = git::tree_gitlinks(dir, "HEAD").await?;
    if !nested.is_empty() {
        let declared = git::gitmodules(dir, "HEAD").await?;
        verify_gitlinks(dir, &nested, &declared, None, display, depth + 1).await?;
    }
    if is_dirty(dir).await? {
        return fail(format!(
            "Submodule {display} has uncommitted changes. Commit and push them in the submodule, then move again."
        ));
    }
    // Remote-tracking evidence, for full and shallow clones alike.
    let args = ["rev-list", "-n", "1", "HEAD", "--not", "--remotes"];
    let unpushed = git(dir, &args, Opts::lenient()).await?;
    if unpushed.exit_code != 0 || !unpushed.stdout.trim().is_empty() {
        let head = match expected {
            Some(expected) => expected.to_owned(),
            None => out(dir, &["rev-parse", "--verify", "HEAD"]).await?,
        };
        return fail(format!(
            "Submodule {display} is at commit {}, which is not on any remote tracking branch. Push the submodule commits (or fetch/unshallow its remote branches), then move again.",
            head.get(..12).unwrap_or(&head)
        ));
    }
    Ok(())
}

async fn is_dirty(dir: &str) -> Result<bool> {
    let env = vec![("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned())];
    let status = git(dir, &STATUS_ARGS, with_env(&env)).await?;
    Ok(!status.stdout.is_empty())
}

/// A separate repository the bundle leaves behind must have nothing uncommitted.
async fn require_clean_repository(folder: &Folder, packed: &str) -> Result<()> {
    let present = Path::new(&folder.path)
        .try_exists()
        .map_err(|error| io_step("status", &error))?;
    if !present {
        return Ok(());
    }
    let top_level = git(
        &folder.path,
        &["rev-parse", "--show-toplevel"],
        Opts::lenient(),
    )
    .await?;
    if top_level.exit_code != 0 || git::one_line(&top_level.stdout) == packed {
        return Ok(());
    }
    if is_dirty(&folder.path).await? {
        return fail(format!(
            "Tracked repository {} has uncommitted changes that a move would leave behind. Commit and push them there, then move again.",
            folder.name
        ));
    }
    Ok(())
}

struct Snapshot {
    snapshot: String,
    staged: Option<String>,
    uncommitted: bool,
    tip_tree: String,
    index_tree: String,
    tree: String,
}

/// The private index and its companions, gone once the snapshot is taken or has failed.
struct PrivateIndex(String);

impl PrivateIndex {
    fn force_added(&self) -> String {
        format!("{}-force-added", self.0)
    }
}

impl Drop for PrivateIndex {
    fn drop(&mut self) {
        for file in [
            self.0.clone(),
            format!("{}.lock", self.0),
            self.force_added(),
        ] {
            let _ = std::fs::remove_file(file);
        }
    }
}

struct Taking<'a> {
    top_level: &'a str,
    tip: &'a str,
    index: String,
    message: &'a str,
    /// Another checkout's work, which becomes a branch: a staged version keeps its own commit.
    extra: bool,
    disables: Configs,
}

/// `snapshotWorkingTree`: the working tree as a commit on `tip`. Ignored files stay behind unless
/// the index tracks them.
async fn snapshot_working_tree(input: Taking<'_>) -> Result<Snapshot> {
    let Taking { top_level, tip, .. } = input;
    let index = PrivateIndex(input.index);
    let mut env = git::no_hooks_env(&input.disables, Vec::new(), &[]);
    env.push(("GIT_INDEX_FILE".to_owned(), index.0.clone()));
    env.extend(IDENTITY.map(|(k, v)| (k.to_owned(), v.to_owned())));
    let run = async |args: &[&str]| git(top_level, &quiet(args), with_env(&env)).await;

    let tip_tree = out(top_level, &["rev-parse", &format!("{tip}^{{tree}}")]).await?;
    let user_index = out_path(
        top_level,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )
    .await?;
    let step = |error: &std::io::Error| io_step("index", error);
    let modified = match std::fs::metadata(&user_index) {
        Ok(meta) => {
            std::fs::copy(&user_index, &index.0).map_err(|error| step(&error))?;
            Some(meta.modified().map_err(|error| step(&error))?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(step(&error)),
    };
    let links = git::index_gitlinks(top_level, &env).await?;
    let joined = |paths: &std::collections::BTreeSet<String>| {
        paths.iter().cloned().collect::<Vec<_>>().join(", ")
    };
    if !links.unmerged.is_empty() {
        return fail(format!(
            "Submodule {} has merge conflicts. Resolve them, then move again.",
            joined(&links.unmerged)
        ));
    }
    if !links.unmerged_files.is_empty() {
        return fail(format!(
            "Resolve the merge conflicts in {}, then move again.",
            joined(&links.unmerged_files)
        ));
    }
    let args = [
        "ls-files",
        "-z",
        "--cached",
        "--ignored",
        "--exclude-standard",
        "--full-name",
    ];
    let force_added = records(top_level, &args, &env).await?;
    let mut index_tree = tip_tree.clone();
    if modified.is_some() {
        let written = git(
            top_level,
            &quiet(&["write-tree"]),
            Opts {
                lenient: true,
                ..with_env(&env)
            },
        )
        .await?;
        if written.exit_code == 0 {
            index_tree = written.stdout.trim().to_owned();
        } else if input.extra {
            return fail("Its staged changes could not be read.");
        }
    }
    match modified.filter(|_| !links.flagged) {
        Some(modified) => {
            // Keeps unchanged entries' stat cache, so `add` need not clean every large asset, and
            // git's racy-file check, even if copying or `read-tree` advanced the timestamp.
            run(&["read-tree", "--reset", tip]).await?;
            let since = modified
                .checked_sub(Duration::from_millis(1))
                .unwrap_or(modified);
            std::fs::File::options()
                .write(true)
                .open(&index.0)
                .and_then(|file| file.set_modified(since))
                .map_err(|error| step(&error))?;
        }
        None => {
            run(&["read-tree", tip]).await?;
        }
    }
    // `:/` is the whole working tree, wherever in it the thread's checkout sits.
    run(&["add", "--all", "--", ":/"]).await?;
    // `add --all` skips ignored paths that HEAD lacks, even when the user force-added them. A
    // directory now at such a path would pull in every ignored file beneath it.
    let on_disk: Vec<&String> = force_added
        .iter()
        .filter(|entry| {
            std::fs::metadata(Path::new(top_level).join(entry)).is_ok_and(|meta| !meta.is_dir())
        })
        .collect();
    if !on_disk.is_empty() {
        let mut listed = String::new();
        for path in on_disk {
            listed.push_str(path);
            listed.push('\0');
        }
        let file = index.force_added();
        std::fs::write(&file, listed).map_err(|error| io_step("add", &error))?;
        let mut literal = env.clone();
        literal.push(("GIT_LITERAL_PATHSPECS".to_owned(), "1".to_owned()));
        let from_file = format!("--pathspec-from-file={file}");
        let args = quiet(&["add", "--force", &from_file, "--pathspec-file-nul"]);
        git(top_level, &args, with_env(&literal)).await?;
    }
    let tree = run(&["write-tree"]).await?.stdout.trim().to_owned();
    let snapshot_links = git::tree_gitlinks(top_level, &tree).await?;
    let tip_links = if snapshot_links.is_empty() && links.staged.is_empty() {
        IndexMap::new()
    } else {
        git::tree_gitlinks(top_level, tip).await?
    };
    // A staged gitlink change the snapshot did not capture, a removal included, would be lost.
    let paths: indexmap::IndexSet<&String> = tip_links
        .keys()
        .chain(links.staged.keys())
        .chain(snapshot_links.keys())
        .collect();
    for path in paths {
        let staged = links.staged.get(path);
        if staged == tip_links.get(path) || staged == snapshot_links.get(path) {
            continue;
        }
        return fail(if staged.is_none() {
            format!(
                "Submodule {path} is staged for removal while its directory remains. Remove the directory or commit the removal, then move again."
            )
        } else {
            format!(
                "Submodule {path} has a staged commit change that differs from its working tree. Commit it or update the submodule checkout, then move again."
            )
        });
    }
    if !snapshot_links.is_empty() {
        let declared = git::gitmodules(top_level, &tree).await?;
        verify_gitlinks(
            top_level,
            &snapshot_links,
            &declared,
            Some(&tip_links),
            "",
            0,
        )
        .await?;
    }
    let commit = async |tree: &str, parent: &str, message: &str| -> Result<String> {
        let made = run(&["commit-tree", tree, "-p", parent, "-m", message]).await?;
        Ok(made.stdout.trim().to_owned())
    };
    // The main checkout restores its index separately. On a branch, a distinct staged version
    // lives in the commit immediately before the working tree.
    let staged = if index_tree == tip_tree || (input.extra && index_tree == tree) {
        None
    } else {
        Some(commit(&index_tree, tip, "T3 Code handoff index").await?)
    };
    let uncommitted = tree != tip_tree || staged.is_some();
    let snapshot = if input.extra && !uncommitted {
        tip.to_owned()
    } else {
        let parent = staged.as_deref().filter(|_| input.extra).unwrap_or(tip);
        commit(&tree, parent, input.message).await?
    };
    Ok(Snapshot {
        snapshot,
        staged,
        uncommitted,
        tip_tree,
        index_tree,
        tree,
    })
}

async fn common_dir(top_level: &str) -> Result<String> {
    out_path(
        top_level,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await
}

async fn git_dir(top_level: &str) -> Result<String> {
    out_path(
        top_level,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )
    .await
}

struct Main<'a> {
    top_level: &'a str,
    repository: &'a str,
    snapshot: &'a str,
    remote: Option<&'a str>,
}

/// `packExtra`: what another checkout adds to the bundle.
async fn pack_extra(main: &Main<'_>, asked: &Asked, index_name: &str) -> Result<Extra> {
    let nothing = Extra::nothing(asked);
    let Some(cwd) = &asked.cwd else {
        let reference = format!("refs/heads/{}", asked.branch);
        let args = ["rev-parse", "--verify", "--quiet", &reference];
        let found = git(main.top_level, &args, Opts::lenient()).await?;
        if found.exit_code != 0 {
            return Ok(Extra::left(asked, "The branch no longer exists here."));
        }
        let commit = found.stdout.trim().to_owned();
        let lfs =
            require_lfs_on_remote(main.top_level, &commit, main.remote, &[&commit], None).await?;
        return Ok(Extra {
            commit: Some(commit),
            lfs,
            ..nothing
        });
    };
    if !Path::new(cwd).exists() || !ok(cwd, &["rev-parse", "--verify", "HEAD"]).await? {
        return Ok(Extra::left(asked, "The checkout is no longer available."));
    }
    let top_level = out_path(cwd, &["rev-parse", "--show-toplevel"]).await?;
    if top_level == main.top_level {
        return Ok(nothing);
    }
    if common_dir(&top_level).await? != main.repository {
        return Ok(Extra::left(
            asked,
            "It is a checkout of another repository.",
        ));
    }
    let tip = out(&top_level, &["rev-parse", "HEAD"]).await?;
    let taken = snapshot_working_tree(Taking {
        top_level: &top_level,
        tip: &tip,
        index: format!(
            "{}/t3-handoff-index-{index_name}",
            git_dir(&top_level).await?
        ),
        message: "Uncommitted work when its thread moved",
        extra: true,
        disables: git::configured_hook_disables(&top_level, None, None).await?,
    })
    .await?;
    let commit = taken.snapshot;
    if !taken.uncommitted {
        let args = ["merge-base", "--is-ancestor", &commit, main.snapshot];
        if ok(main.top_level, &args).await? {
            return Ok(nothing);
        }
        if let Some(remote) = main.remote {
            let remotes = format!("--remotes={remote}");
            let args = ["rev-list", "-n", "1", &commit, "--not", &remotes];
            if out(main.top_level, &args).await?.is_empty() {
                return Ok(Extra {
                    pushed_commit: Some(commit),
                    ..nothing
                });
            }
        }
    }
    let trees = [
        taken.tip_tree.as_str(),
        taken.index_tree.as_str(),
        taken.tree.as_str(),
    ];
    let lfs = require_lfs_on_remote(&top_level, &tip, main.remote, &trees, None).await?;
    Ok(Extra {
        commit: Some(commit),
        lfs,
        uncommitted: taken.uncommitted,
        separate_index: taken.staged.is_some(),
        ..nothing
    })
}

struct Bundling<'a> {
    top_level: &'a str,
    handoff_id: &'a str,
    path: &'a str,
    taken: &'a Snapshot,
    remote: Option<&'a str>,
    env: &'a Env,
}

/// Writes the bundle and says how large it is. Its refs exist only while git writes it.
async fn write_bundle(input: &Bundling<'_>, extras: &[Extra]) -> Result<u64> {
    let mut refs = vec![(
        handoff_ref(input.handoff_id, "snapshot"),
        input.taken.snapshot.clone(),
    )];
    if let Some(staged) = &input.taken.staged {
        refs.push((handoff_ref(input.handoff_id, "index"), staged.clone()));
    }
    // One temporary commit keeps every branch tip reachable, including tips `git bundle` would
    // otherwise omit because they have since been pushed.
    let parents: indexmap::IndexSet<&str> = extras
        .iter()
        .filter_map(|extra| extra.commit.as_deref())
        .collect();
    if !parents.is_empty() {
        let message = format!("T3 Code handoff branches {}", input.handoff_id);
        let mut args = quiet(&["commit-tree", &input.taken.tree]);
        for parent in &parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", &message]);
        let mut env = input.env.clone();
        env.extend(IDENTITY.map(|(k, v)| (k.to_owned(), v.to_owned())));
        let held = git(input.top_level, &args, with_env(&env)).await?;
        refs.push((
            handoff_ref(input.handoff_id, "branches"),
            held.stdout.trim().to_owned(),
        ));
    }
    let written = async {
        for (name, commit) in &refs {
            let args = quiet(&["update-ref", name, commit]);
            git(input.top_level, &args, with_env(input.env)).await?;
        }
        // Only what the base remote lacks: the peer fetches the rest from it.
        let remotes = input.remote.map(|remote| format!("--remotes={remote}"));
        let mut args = vec!["bundle", "create", input.path];
        args.extend(refs.iter().map(|(name, _)| name.as_str()));
        if let Some(remotes) = &remotes {
            args.extend(["--not", remotes]);
        }
        git(input.top_level, &args, Opts::default()).await
    }
    .await;
    for (name, _) in &refs {
        let args = quiet(&["update-ref", "-d", name]);
        let _ = git(input.top_level, &args, with_env(input.env)).await;
    }
    written?;
    std::fs::metadata(input.path)
        .map(|meta| meta.len())
        .map_err(|error| {
            eprintln!("handoff-git bundle: {error}");
            GitError::new("The bundle was not written.")
        })
}

pub async fn pack(
    cwd: &str,
    handoff_id: &str,
    out_dir: &str,
    folders: &[Folder],
    asked: &[Asked],
) -> Result<Package> {
    if !can_pack(cwd).await {
        return fail(format!("{cwd} is not a git checkout with a commit."));
    }
    // The root first, so every whole-tree check covers sibling directories too.
    let top_level = out_path(cwd, &["rev-parse", "--show-toplevel"]).await?;
    let tip = out(&top_level, &["rev-parse", "HEAD"]).await?;
    for folder in folders {
        require_clean_repository(folder, &top_level).await?;
    }
    let head = git(
        &top_level,
        &["symbolic-ref", "--quiet", "HEAD"],
        Opts::lenient(),
    )
    .await?;
    let branch = (head.exit_code == 0)
        .then(|| crate::vcs::driver::trim_ascii(&head.stdout).strip_prefix("refs/heads/"))
        .flatten()
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let disables = git::configured_hook_disables(&top_level, None, None).await?;
    let env = git::no_hooks_env(&disables, Vec::new(), &[]);
    let taken = snapshot_working_tree(Taking {
        top_level: &top_level,
        tip: &tip,
        index: format!(
            "{}/t3-handoff-index-{handoff_id}",
            git_dir(&top_level).await?
        ),
        message: &format!("T3 Code handoff {handoff_id}"),
        extra: false,
        disables,
    })
    .await?;
    // `origin` first: the peer most likely has it. The branch's own remote covers a clone without.
    let remote = git::first_remote(
        &top_level,
        [
            Some("origin".to_owned()),
            git::configured_remote(&top_level, branch.as_deref()).await?,
        ],
    )
    .await?
    .map(|(name, _)| name);
    let trees = [
        taken.tip_tree.as_str(),
        taken.index_tree.as_str(),
        taken.tree.as_str(),
    ];
    let checkout = Checkout {
        index: taken.index_tree.clone(),
        working: taken.tree.clone(),
    };
    let lfs =
        require_lfs_on_remote(&top_level, &tip, remote.as_deref(), &trees, Some(checkout)).await?;
    let repository = common_dir(&top_level).await?;
    let main = Main {
        top_level: &top_level,
        repository: &repository,
        snapshot: &taken.snapshot,
        remote: remote.as_deref(),
    };
    // One that cannot travel stays behind with its reason; the thread still moves.
    let mut extras: Vec<Extra> = Vec::new();
    let mut carried = 0;
    for (position, asked) in asked.iter().enumerate() {
        if carried >= MAX_SUBAGENT_BRANCHES {
            extras.push(Extra::left(
                asked,
                format!("A move carries at most {MAX_SUBAGENT_BRANCHES} subagent branches."),
            ));
            continue;
        }
        let packed = pack_extra(&main, asked, &format!("{handoff_id}-{position}"))
            .await
            .unwrap_or_else(|error| Extra::left(asked, super::utf16_prefix(&error.message, 512)));
        carried += usize::from(packed.commit.is_some());
        extras.push(packed);
    }
    let bundle_path = format!("{out_dir}/{handoff_id}.bundle");
    let bundling = Bundling {
        top_level: &top_level,
        handoff_id,
        path: &bundle_path,
        taken: &taken,
        remote: remote.as_deref(),
        env: &env,
    };
    let mut bundle_bytes = write_bundle(&bundling, &extras).await?;
    // The thread's own work moves even when the subagents' work does not fit beside it.
    if bundle_bytes > MAX_BUNDLE_BYTES && extras.iter().any(|extra| extra.commit.is_some()) {
        for extra in extras.iter_mut().filter(|extra| extra.commit.is_some()) {
            extra.commit = None;
            extra.uncommitted = false;
            extra.lfs = false;
            extra.left = Some("It did not fit in the move beside the thread's own work.".into());
        }
        bundle_bytes = write_bundle(&bundling, &extras).await?;
    }
    if bundle_bytes > MAX_BUNDLE_BYTES {
        let _ = std::fs::remove_file(&bundle_path);
        return fail(format!(
            "The unpushed work is {} MiB, over the {} MiB a handoff carries. Push the branch, then hand off again.",
            bundle_bytes.div_ceil(1024 * 1024),
            MAX_BUNDLE_BYTES / 1024 / 1024
        ));
    }
    Ok(Package {
        bundle_path,
        bundle_bytes,
        branch,
        tip,
        snapshot: taken.snapshot,
        lfs,
        extras,
    })
}
