//! Submodules of a moved checkout (`HandoffGit`'s `checkOutAndVerifySubmodules`): cloned into the
//! new worktree's own git directory with hooks, templates and LFS filters off, then checked.

use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use indexmap::IndexMap;

use super::git::{
    self, Configs, Env, GitError, NO_HOOKS_ARGS, Opts, Result, fail, git, io_step, ok, out_path,
};
use super::pack::MAX_SUBMODULE_DEPTH;

const PROBE_BRANCH: &str = "t3-handoff-init";
pub const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(120);

const NON_INTERACTIVE: [(&str, &str); 7] = [
    ("GCM_INTERACTIVE", "never"),
    ("GIT_ASKPASS", ""),
    ("GIT_LFS_SKIP_SMUDGE", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("SSH_ASKPASS", ""),
    ("SSH_ASKPASS_REQUIRE", "never"),
    ("GIT_PROTOCOL_FROM_USER", "0"),
];

#[derive(Clone)]
pub struct Planned {
    pub name: String,
    pub path: String,
    pub sha: String,
    pub url: String,
    pub trusted_parent: bool,
}

fn overlaps(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

fn display(prefix: &str, path: &str) -> String {
    if prefix.is_empty() {
        path.to_owned()
    } else {
        format!("{prefix}/{path}")
    }
}

/// `findSubmoduleOverlap`.
pub fn require_no_overlap(planned: &[Planned], prefix: &str) -> Result<()> {
    for (index, left) in planned.iter().enumerate() {
        for right in &planned[index + 1..] {
            let (a, b) = (display(prefix, &left.path), display(prefix, &right.path));
            if overlaps(&left.name, &right.name) {
                return fail(format!(
                    "Submodules {a} and {b} have overlapping Git metadata names ({} and {}).",
                    left.name, right.name
                ));
            }
            if overlaps(&left.path, &right.path) {
                return fail(format!(
                    "Submodules {a} and {b} have overlapping checkout paths."
                ));
            }
        }
    }
    Ok(())
}

enum Kind {
    Missing,
    Directory,
    File,
    Other,
}

fn kind_of(path: &Path) -> Result<Kind> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Kind::Directory),
        Ok(meta) if meta.is_file() => Ok(Kind::File),
        Ok(_) => Ok(Kind::Other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Kind::Missing),
        Err(error) => Err(io_step("submodule", &error)),
    }
}

fn real(path: &Path) -> Result<std::path::PathBuf> {
    std::fs::canonicalize(path).map_err(|error| io_step("submodule", &error))
}

/// Git's own submodule path guards, before anything is probed or cloned: no symlink in the
/// checkout or metadata path, an empty target, and no metadata inside another git directory.
fn validate_paths(parent: &str, parent_git: &str, sub: &Planned, shown: &str) -> Result<()> {
    let refuse = |what: &str| fail(format!("Submodule {shown} {what}"));
    let mut target = std::path::PathBuf::from(parent);
    let mut exists = true;
    for segment in sub.path.split('/') {
        target.push(segment);
        match kind_of(&target)? {
            Kind::Missing => {
                exists = false;
                break;
            }
            Kind::Directory => {}
            _ => return refuse("has an unsafe checkout path."),
        }
    }
    if exists {
        let (parent, target) = (real(Path::new(parent))?, real(&target)?);
        if target == parent || !target.starts_with(&parent) {
            return refuse("resolves outside the worktree.");
        }
        let mut entries =
            std::fs::read_dir(&target).map_err(|error| io_step("submodule", &error))?;
        if entries.next().is_some() {
            return refuse("checkout directory is not empty.");
        }
    }
    let git_real = real(Path::new(parent_git))?;
    let mut meta = std::path::PathBuf::from(parent_git);
    let segments: Vec<&str> = std::iter::once("modules")
        .chain(sub.name.split('/'))
        .collect();
    for (index, segment) in segments.iter().enumerate() {
        meta.push(segment);
        match kind_of(&meta)? {
            Kind::Missing => break,
            Kind::Directory => {}
            _ => return refuse("has an unsafe Git metadata path."),
        }
        if index == segments.len() - 1 {
            return refuse("metadata path overlaps another submodule.");
        }
        // A git directory is a HEAD file with a commondir file, or with objects and refs, so
        // sibling names like `deps/objects` and `deps/library` are allowed.
        if index > 0 && matches!(kind_of(&meta.join("HEAD"))?, Kind::File) {
            let linked = matches!(kind_of(&meta.join("commondir"))?, Kind::File);
            let own = matches!(kind_of(&meta.join("objects"))?, Kind::Directory)
                && matches!(kind_of(&meta.join("refs"))?, Kind::Directory);
            if linked || own {
                return refuse("metadata path sits inside another submodule's Git directory.");
            }
        }
        let resolved = real(&meta)?;
        if resolved == git_real || !resolved.starts_with(&git_real) {
            return refuse("metadata path resolves outside the Git directory.");
        }
    }
    Ok(())
}

/// The hooks git would configure for the submodule's future git directory and remote, read from
/// a stand-in, so `gitdir:` and `hasconfig:` includes cannot bring one in during the clone.
async fn future_hook_disables(parent: &str, parent_git: &str, sub: &Planned) -> Result<Configs> {
    let mut probe = std::path::PathBuf::from(parent_git);
    let mut created = None;
    for segment in std::iter::once("modules").chain(sub.name.split('/')) {
        probe.push(segment);
        if created.is_none() && !probe.try_exists().unwrap_or(true) {
            created = Some(probe.clone());
        }
    }
    let git_dir = probe.to_string_lossy().into_owned();
    let read = git::configured_hook_disables(parent, Some(&git_dir), Some(&sub.url));
    let Some(created) = created else {
        return read.await;
    };
    let made = std::fs::create_dir_all(probe.join("objects"))
        .and_then(|()| std::fs::create_dir_all(probe.join("refs")))
        .and_then(|()| {
            std::fs::write(
                probe.join("HEAD"),
                format!("ref: refs/heads/{PROBE_BRANCH}\n"),
            )
        });
    let disables = match made {
        Ok(()) => read.await,
        Err(error) => Err(io_step("config", &error)),
    };
    let _ = std::fs::remove_dir_all(created);
    disables
}

fn submodule_env(disables: &Configs, extra: &[(&str, &str)]) -> Env {
    let base = NON_INTERACTIVE
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec();
    let fixed = [
        ("protocol.ext.allow", "never"),
        ("submodule.recurse", "false"),
    ];
    let extra: Vec<(&str, &str)> = fixed.iter().chain(extra).copied().collect();
    git::no_hooks_env(disables, base, &extra)
}

pub struct Checkout<'a> {
    pub recursive: bool,
    pub fenced: bool,
    pub deadline: Instant,
    pub prefix: &'a str,
    pub depth: usize,
}

pub fn check_out<'a>(
    parent: &'a str,
    planned: &'a [Planned],
    disables: &'a Configs,
    options: Checkout<'a>,
) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        let Checkout { prefix, depth, .. } = options;
        if depth > MAX_SUBMODULE_DEPTH {
            return fail(format!(
                "Submodule nesting at {prefix} is too deep to check out."
            ));
        }
        require_no_overlap(planned, prefix)?;
        let parent_git = out_path(
            parent,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        )
        .await?;
        for sub in planned {
            let shown = display(prefix, &sub.path);
            validate_paths(parent, &parent_git, sub, &shown)?;
            let checkout = One {
                parent,
                parent_git: &parent_git,
                sub,
                shown: &shown,
                deadline: options.deadline,
            };
            let sub_disables = checkout.run(disables).await?;
            if !options.recursive {
                continue;
            }
            let sub_dir = checkout.dir();
            let nested = nested_of(&sub_dir, sub, &shown, options.fenced).await?;
            if !nested.is_empty() {
                let below = Checkout {
                    prefix: &shown,
                    depth: depth + 1,
                    ..options
                };
                check_out(&sub_dir, &nested, &sub_disables, below).await?;
            }
        }
        Ok(())
    })
}

async fn nested_of(dir: &str, sub: &Planned, shown: &str, fenced: bool) -> Result<Vec<Planned>> {
    let links: IndexMap<String, String> = git::tree_gitlinks(dir, "HEAD").await?;
    if links.is_empty() {
        return Ok(Vec::new());
    }
    let declared = git::gitmodules(dir, "HEAD").await?;
    let mut nested = Vec::new();
    for (path, sha) in links {
        let Some(declaration) = declared.get(&path) else {
            continue;
        };
        let nested_shown = format!("{shown}/{path}");
        if fenced && !sub.trusted_parent {
            return fail(format!(
                "Submodule {nested_shown} comes from a changed submodule commit, which requires a full-access link."
            ));
        }
        nested.push(Planned {
            name: declaration.name.clone(),
            url: git::declared_url(
                Some(&sub.url),
                declaration.valid_url()?,
                &nested_shown,
                None,
            )?,
            path,
            sha,
            trusted_parent: sub.trusted_parent,
        });
    }
    Ok(nested)
}

struct One<'a> {
    parent: &'a str,
    parent_git: &'a str,
    sub: &'a Planned,
    shown: &'a str,
    deadline: Instant,
}

impl One<'_> {
    fn dir(&self) -> String {
        format!("{}/{}", self.parent, self.sub.path)
    }

    fn timed_out(&self) -> GitError {
        GitError::new(format!(
            "Checking out submodule {} took too long. Check network speed or repository access on this machine, then move again.",
            self.shown
        ))
    }

    fn failed(&self) -> GitError {
        GitError::new(format!(
            "Submodule {} at commit {} could not be checked out here. Push the submodule commits and check repository access on this machine, then move again.",
            self.shown,
            self.sub.sha.get(..12).unwrap_or(&self.sub.sha)
        ))
    }

    /// A step that may reach the network, within what is left of the move's time.
    async fn step(&self, cwd: &str, args: &[&str], env: &Env) -> Result<()> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(self.timed_out());
        }
        let opts = Opts {
            env,
            timeout_ms: Some(left.as_millis().max(1) as u64),
            ..Opts::default()
        };
        let args: Vec<&str> = NO_HOOKS_ARGS.iter().chain(args).copied().collect();
        match git(cwd, &args, opts).await {
            Ok(_) => Ok(()),
            Err(error) if error.timed_out => Err(self.timed_out()),
            Err(_) => Err(self.failed()),
        }
    }

    /// Clones, checks out and verifies the submodule; returns the hook switch-offs its own
    /// configuration needs.
    async fn run(&self, disables: &Configs) -> Result<Configs> {
        let sub = self.sub;
        let dir = self.dir();
        let modules = format!("{}/modules/{}", self.parent_git, sub.name);
        let mut known = disables.clone();
        known.extend(future_hook_disables(self.parent, self.parent_git, sub).await?);
        if let Some(above) = Path::new(&modules).parent() {
            std::fs::create_dir_all(above).map_err(|error| {
                eprintln!("handoff-git submodule: {error}");
                self.failed()
            })?;
        }
        let default_branch = format!("init.defaultBranch={PROBE_BRANCH}");
        let clone = [
            "-c",
            &default_branch,
            "clone",
            "--quiet",
            "--no-checkout",
            "--template=",
            "--separate-git-dir",
            &modules,
            "--",
            &sub.url,
            &dir,
        ];
        let env = submodule_env(
            &known,
            &[
                ("init.defaultBranch", PROBE_BRANCH),
                ("init.templateDir", ""),
            ],
        );
        self.step(self.parent, &clone, &env).await?;
        if !Path::new(&dir).join(".git").exists() {
            return Err(self.failed());
        }
        known.extend(git::configured_hook_disables(&dir, None, None).await?);
        let env = submodule_env(&known, &[]);
        let commit = format!("{}^{{commit}}", sub.sha);
        let has_commit = async || ok(&dir, &["cat-file", "-e", &commit]).await;
        if !has_commit().await? {
            let fetch = ["fetch", "--quiet", "--no-tags", "origin", &sub.sha];
            self.step(&dir, &fetch, &env).await?;
            if !has_commit().await? {
                return Err(self.failed());
            }
        }
        // Before the checkout, so no smudge filter can contact an untrusted `.lfsconfig` URL.
        git::require_no_lfs(&dir, &sub.sha).await?;
        let checkout = ["checkout", "--quiet", "--detach", "--force", &sub.sha];
        self.step(&dir, &checkout, &env).await?;
        self.verify(&dir).await?;
        Ok(known)
    }

    async fn verify(&self, dir: &str) -> Result<()> {
        let head = git(dir, &["rev-parse", "--verify", "HEAD"], Opts::lenient()).await?;
        let index = git(dir, &["rev-parse", "--git-path", "index"], Opts::lenient()).await?;
        let index_path = git::one_line(&index.stdout);
        let status = git(
            dir,
            &[
                "--no-optional-locks",
                "-c",
                "status.showStash=false",
                "status",
                "--porcelain=v2",
                "-z",
                "--ignore-submodules=all",
                "--untracked-files=no",
            ],
            Opts::lenient(),
        )
        .await?;
        let whole = head.exit_code == 0
            && head.stdout.trim() == self.sub.sha
            && index.exit_code == 0
            && !index_path.is_empty()
            && Path::new(dir).join(index_path).exists()
            && status.exit_code == 0
            && status.stdout.is_empty();
        if whole { Ok(()) } else { Err(self.failed()) }
    }
}
