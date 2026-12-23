//! `HandoffGit.apply`: a bundle becomes a new worktree on its branch, with the working tree as it
//! was. It touches only the checkout it creates, moves an existing branch only forward, and takes
//! back what it did when a step fails.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::git::{
    self, Configs, Env, GitError, MOVED_BRANCH_PREFIX, NO_HOOKS_ARGS, Opts, Result, fail, git,
    handoff_ref, ok, out, out_path, records,
};
use super::submodules::{self, Planned};

pub struct Input {
    pub repo_root: String,
    pub worktree_path: String,
    pub handoff_id: String,
    pub bundle_path: String,
    pub branch: Option<String>,
    pub tip: String,
    pub snapshot: String,
    /// The project's saved `worktreeSubmodules`; unset falls back to the checkout's own `t3.json`.
    pub submodules: Option<String>,
    /// The move arrived over a link below full access.
    pub fenced: bool,
    /// Commits the bundle also holds, each to become a branch here: name, commit.
    pub extras: Vec<(String, String)>,
}

enum Step {
    DeleteRefs(Vec<String>),
    /// Puts a branch back, unless a checkout claimed it since: ref, what the move set, before.
    Branch(String, String, Option<String>),
    Worktree(String),
}

/// What an apply did, to take back in reverse.
pub struct Undo {
    repo: String,
    common_dir: String,
    env: Env,
    steps: Vec<Step>,
}

impl Undo {
    /// Takes the checkout and the branch changes back out, for a caller that fails later.
    pub async fn run(self) {
        let lock = repo_lock(&self.common_dir);
        let _guard = lock.lock().await;
        self.roll_back().await;
    }

    async fn roll_back(self) {
        for step in self.steps.iter().rev() {
            match step {
                Step::DeleteRefs(refs) => {
                    for name in refs {
                        let _ = self.git(&["update-ref", "-d", name]).await;
                    }
                }
                Step::Worktree(path) => {
                    let _ = self.git(&["worktree", "remove", "--force", path]).await;
                }
                Step::Branch(name, set, before) => {
                    if !branch_available(&self.repo, name).await.unwrap_or(false) {
                        continue;
                    }
                    let _ = match before {
                        None => self.git(&["update-ref", "-d", name, set]).await,
                        Some(before) => self.git(&["update-ref", name, before, set]).await,
                    };
                }
            }
        }
    }

    async fn git(&self, args: &[&str]) -> Result<()> {
        quiet(&self.repo, args, &self.env).await.map(|_| ())
    }
}

/// Serializes branch updates and worktree creation per repository; submodule clones run outside
/// it, on a worktree already claimed.
fn repo_lock(common_dir: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<super::KeyedLocks> =
        std::sync::LazyLock::new(Default::default);
    LOCKS.get(common_dir)
}

async fn quiet(cwd: &str, args: &[&str], env: &Env) -> Result<crate::vcs::process::Output> {
    let args: Vec<&str> = NO_HOOKS_ARGS.iter().chain(args).copied().collect();
    let opts = Opts {
        env,
        ..Opts::default()
    };
    git(cwd, &args, opts).await
}

/// Whether no checkout has the branch.
async fn branch_available(repo: &str, reference: &str) -> Result<bool> {
    let held = format!("branch {reference}");
    let fields = records(repo, &["worktree", "list", "--porcelain", "-z"], &[]).await?;
    Ok(!fields.contains(&held))
}

async fn verified(repo: &str, bundle: &str) -> Result<bool> {
    ok(repo, &["bundle", "verify", bundle]).await
}

/// The bundle builds on commits the sender's base remote has; fetches them if missing. This
/// checkout may not track the branch yet, so its other remotes are tried after that one.
async fn require_base(repo: &str, input: &Input, env: &Env) -> Result<()> {
    if verified(repo, &input.bundle_path).await? {
        return Ok(());
    }
    let remotes = out(repo, &["remote"]).await?;
    let remotes: Vec<&str> = remotes.lines().filter(|name| !name.is_empty()).collect();
    let own = git::configured_remote(repo, input.branch.as_deref()).await?;
    let candidates: indexmap::IndexSet<&str> = own
        .as_deref()
        .into_iter()
        .chain(["origin"])
        .filter(|name| remotes.contains(name))
        .chain(remotes.iter().copied())
        .collect();
    for name in candidates {
        let mut args = NO_HOOKS_ARGS.to_vec();
        args.extend(["fetch", "--quiet", "--no-recurse-submodules", name]);
        let opts = Opts {
            env,
            lenient: true,
            ..Opts::default()
        };
        // A remote that stops answering should not keep the others from being tried.
        if let Err(error) = git(repo, &args, opts).await
            && !error.timed_out
        {
            return Err(error);
        }
        if verified(repo, &input.bundle_path).await? {
            return Ok(());
        }
    }
    fail(
        "This checkout lacks the commits the handoff builds on, even after fetching. Push the branch where it came from, then hand off again.",
    )
}

/// `<commit> <parent>...`, as `rev-list --parents` prints it.
async fn lineage(repo: &str, commit: &str) -> Result<String> {
    out(repo, &["rev-list", "--parents", "-n", "1", commit]).await
}

/// The commit the sender had staged, when the bundle holds one, once everything in it is what
/// the import says it is.
async fn check_contents(repo: &str, input: &Input, has_staged: bool) -> Result<Option<String>> {
    let reference = |name: &str| handoff_ref(&input.handoff_id, name);
    let snapshot = reference("snapshot");
    if out(repo, &["rev-parse", &snapshot]).await? != input.snapshot {
        return fail("The bundle does not hold the snapshot it was sent with.");
    }
    // The snapshot is the working tree on top of the tip, and of nothing else.
    if lineage(repo, &snapshot).await? != format!("{} {}", input.snapshot, input.tip) {
        return fail("The snapshot was not made on the commit it was sent with.");
    }
    let staged = if has_staged {
        Some(out(repo, &["rev-parse", &reference("index")]).await?)
    } else {
        None
    };
    if let Some(staged) = &staged
        && lineage(repo, staged).await? != format!("{staged} {}", input.tip)
    {
        return fail("The staged changes were not made on the commit they were sent with.");
    }
    if !input.extras.is_empty() {
        let parents = lineage(repo, &reference("branches")).await?;
        let sent: Vec<&str> = parents.split(' ').skip(1).collect();
        for (branch, commit) in &input.extras {
            if !sent.contains(&commit.as_str())
                || !branch.starts_with(MOVED_BRANCH_PREFIX)
                || !ok(repo, &["check-ref-format", &format!("refs/heads/{branch}")]).await?
            {
                return fail("The bundle does not hold the subagent work it was sent with.");
            }
        }
    }
    Ok(staged)
}

/// The submodules to check out and how: planned and validated before any branch moves.
async fn plan_submodules(repo: &str, input: &Input) -> Result<(String, Vec<Planned>)> {
    let links = git::tree_gitlinks(repo, &input.snapshot).await?;
    if links.is_empty() {
        return Ok(("none".into(), Vec::new()));
    }
    let tip_links = git::tree_gitlinks(repo, &input.tip).await?;
    let declared = git::gitmodules(repo, &input.snapshot).await?;
    let mode = git::submodule_mode(repo, input.submodules.as_deref()).await;
    let trusted = git::gitmodules(repo, "HEAD").await;
    let trusted = if input.fenced {
        trusted?
    } else {
        trusted.unwrap_or_default()
    };
    let trusted_links = if input.fenced {
        git::tree_gitlinks(repo, "HEAD").await?
    } else {
        Default::default()
    };
    let base = git::first_remote(
        repo,
        [
            git::configured_remote(repo, input.branch.as_deref()).await?,
            Some("origin".into()),
        ],
    )
    .await?
    .map(|(_, url)| url);
    let base = base.as_deref();
    let mut skipped = Vec::new();
    let mut planned = Vec::new();
    for (path, sha) in links {
        let changed = tip_links.get(&path) != Some(&sha);
        let Some(declaration) = declared.get(&path) else {
            if changed {
                return fail(format!(
                    "{path} is an embedded git repository without a .gitmodules entry and cannot be moved."
                ));
            }
            continue;
        };
        let raw = declaration.valid_url()?;
        if mode == "none" {
            if changed {
                skipped.push(path);
            }
            continue;
        }
        let url = git::declared_url(base, raw, &path, Some(repo))?;
        let here = trusted.get(&path);
        let same_name = here.is_some_and(|here| here.name == declaration.name);
        let url_here = here
            .and_then(|here| here.url.as_deref().ok())
            .and_then(|raw| git::resolve_url(base, raw, Some(repo)));
        let configured = if same_name {
            let key = format!("submodule.{}.url", declaration.name);
            let args = ["config", "--local", "--get", "--", &key];
            let answer = git(repo, &args, Opts::lenient()).await?;
            Some(answer.stdout.trim().to_owned())
                .filter(|url| answer.exit_code == 0 && !url.is_empty())
        } else {
            None
        };
        let matches_head = url_here.as_ref() == Some(&url);
        if input.fenced && !matches_head && configured.as_ref() != Some(&url) {
            return fail(format!(
                "Submodule {path} was added or its URL changed, which requires a full-access link."
            ));
        }
        planned.push(Planned {
            name: declaration.name.clone(),
            url: configured
                .filter(|url| matches_head && git::is_safe_submodule_url(url))
                .unwrap_or(url),
            trusted_parent: !input.fenced || trusted_links.get(&path) == Some(&sha),
            path,
            sha,
        });
    }
    if !skipped.is_empty() {
        return fail(format!(
            "This move changes submodule {}, but worktree submodules are set to Skip here. Enable submodules in project settings, then move again.",
            skipped.join(", ")
        ));
    }
    submodules::require_no_overlap(&planned, "")?;
    Ok((mode, planned))
}

/// Points the branches at their commits and creates the worktree, without a checkout. The
/// thread's branch stays with a checkout that already has it, whatever its commit there; the
/// moved work then arrives detached.
async fn claim(input: &Input, undo: &mut Undo) -> Result<Option<String>> {
    let repo = undo.repo.clone();
    let env = undo.env.clone();
    let mut target = input.branch.clone();
    let own = input
        .branch
        .iter()
        .map(|branch| (branch.clone(), input.tip.clone()));
    for (name, commit) in input.extras.iter().cloned().chain(own) {
        let reference = format!("refs/heads/{name}");
        let args = ["rev-parse", "--verify", "--quiet", &reference];
        let existing = git(&repo, &args, Opts::lenient()).await?;
        let previous = (existing.exit_code == 0).then(|| existing.stdout.trim().to_owned());
        if !branch_available(&repo, &reference).await? {
            if target.as_deref() == Some(&name) {
                target = None;
                continue;
            }
            if previous.as_ref() == Some(&commit) {
                continue;
            }
            return fail(format!(
                "{name} is checked out in another worktree here and differs. Switch that checkout off it, then hand off again."
            ));
        }
        if previous.as_ref() == Some(&commit) {
            continue;
        }
        if let Some(previous) = &previous
            && !ok(&repo, &["merge-base", "--is-ancestor", previous, &commit]).await?
        {
            return fail(format!(
                "{name} here has commits the handed-off work lacks. Reconcile the branches, then hand off again."
            ));
        }
        // A compare-and-swap, undone only if it succeeded. A later change wins.
        let expected = previous.as_deref().unwrap_or("");
        quiet(&repo, &["update-ref", &reference, &commit, expected], &env).await?;
        undo.steps.push(Step::Branch(reference, commit, previous));
    }
    // The removal is forced, so it must never meet a checkout that was already there.
    let path = &input.worktree_path;
    if Path::new(path).try_exists().unwrap_or(true) {
        return fail("A checkout already sits where this one would go.");
    }
    // First, since a failing checkout leaves the worktree behind.
    undo.steps.push(Step::Worktree(path.clone()));
    let mut args = vec!["worktree", "add", "--no-checkout"];
    match &target {
        None => args.extend(["--detach", path.as_str(), input.tip.as_str()]),
        Some(branch) => args.extend([path.as_str(), branch.as_str()]),
    }
    quiet(&repo, &args, &env).await?;
    // The branch may have moved between the check above and the checkout.
    if out(path, &["rev-parse", "HEAD"]).await? != input.tip {
        return fail("The branch moved while the handed-off work was being checked out.");
    }
    Ok(target)
}

/// Fills the claimed worktree: the files, its submodules, then the index as it was staged.
async fn fill(
    input: &Input,
    known: &Configs,
    staged: Option<&str>,
    (mode, planned): (&str, &[Planned]),
) -> Result<()> {
    let path = &input.worktree_path;
    // Read again here: worktree-scoped includes (`gitdir:`, `onbranch:`) apply only now.
    let mut disables = known.clone();
    disables.extend(git::configured_hook_disables(path, None, None).await?);
    let disables = git::hook_configs(&disables);
    let env = git::no_hooks_env(
        &disables,
        vec![("GIT_LFS_SKIP_SMUDGE".into(), "1".into())],
        &[
            ("submodule.recurse", "false"),
            // LFS files land as pointers: nothing is downloaded from an address the sent
            // `.lfsconfig` names, and a machine without git-lfs still checks out.
            ("filter.lfs.smudge", ""),
            ("filter.lfs.process", ""),
            ("filter.lfs.required", "false"),
        ],
    );
    let listed = git(
        path,
        &["ls-tree", "-z", "--name-only", &input.snapshot],
        Opts::default(),
    )
    .await?;
    let has_files = !listed.stdout.is_empty();
    if has_files {
        // A sparse checkout would otherwise leave out handed-off files outside its patterns.
        let args = [
            "checkout",
            "--no-overlay",
            "--ignore-skip-worktree-bits",
            &input.snapshot,
            "--",
            ".",
        ];
        quiet(path, &args, &env).await?;
    }
    if mode != "none" && !planned.is_empty() {
        let options = submodules::Checkout {
            recursive: mode == "recursive",
            fenced: input.fenced,
            deadline: Instant::now() + submodules::CHECKOUT_TIMEOUT,
            prefix: "",
            depth: 0,
        };
        submodules::check_out(path, planned, &disables, options).await?;
    }
    // By path, so the index is reset without writing the branch someone may have moved since.
    let mut args = Vec::new();
    if !has_files {
        args.extend(["-c", "core.sparseCheckout=false"]);
    }
    args.extend(["reset", "--quiet", staged.unwrap_or(&input.tip), "--", "."]);
    quiet(path, &args, &env).await.map(|_| ())
}

async fn perform(input: &Input, disables: &Configs, undo: &mut Undo) -> Result<Option<String>> {
    let (repo, env) = (undo.repo.clone(), undo.env.clone());
    require_base(&repo, input, &env).await?;
    let reference = |name: &str| handoff_ref(&input.handoff_id, name);
    let (snapshot, index, branches) = (
        reference("snapshot"),
        reference("index"),
        reference("branches"),
    );
    // Older senders bundle no index; their moves reset the index to the tip.
    let args = ["bundle", "list-heads", &input.bundle_path, &index];
    let heads = git(&repo, &args, Opts::lenient()).await?;
    let has_staged = !heads.stdout.trim().is_empty();
    let mut temporary = vec![snapshot.clone(), index.clone()];
    if !input.extras.is_empty() {
        temporary.push(branches.clone());
    }
    // First: a failing fetch can still leave the refs behind.
    undo.steps.push(Step::DeleteRefs(temporary.clone()));
    // Forced: a try cut off mid-apply leaves these behind, and a retry's snapshot is not a
    // fast-forward of them.
    let mut specs = vec![format!("+{snapshot}:{snapshot}")];
    if has_staged {
        specs.push(format!("+{index}:{index}"));
    }
    if !input.extras.is_empty() {
        specs.push(format!("+{branches}:{branches}"));
    }
    let mut args = vec![
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        &input.bundle_path,
    ];
    args.extend(specs.iter().map(String::as_str));
    quiet(&repo, &args, &env).await?;
    let staged = check_contents(&repo, input, has_staged).await?;
    let (mode, planned) = plan_submodules(&repo, input).await?;
    let branch = {
        let lock = repo_lock(&undo.common_dir);
        let _guard = lock.lock().await;
        claim(input, undo).await?
    };
    fill(input, disables, staged.as_deref(), (&mode, &planned)).await?;
    for name in &temporary {
        let _ = quiet(&repo, &["update-ref", "-d", name], &env).await;
    }
    Ok(branch)
}

/// The branch the new worktree is on (unset: detached), with what takes it all back.
pub async fn apply(input: &Input) -> Result<(Option<String>, Undo)> {
    let repo = out_path(&input.repo_root, &["rev-parse", "--show-toplevel"]).await?;
    let common_dir = out_path(
        &repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await?;
    let disables = git::configured_hook_disables(&repo, None, None).await?;
    let mut undo = Undo {
        env: git::no_hooks_env(&disables, Vec::new(), &[("submodule.recurse", "false")]),
        repo,
        common_dir,
        steps: Vec::new(),
    };
    match perform(input, &disables, &mut undo).await {
        Ok(branch) => Ok((branch, undo)),
        Err(error) => {
            undo.run().await;
            Err::<_, GitError>(error)
        }
    }
}
