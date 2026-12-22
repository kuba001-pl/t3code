//! `HandoffGit`'s shared parts: the git calls a move makes, the submodule and hook rules both
//! ends check, and what a tree's Git LFS pointers need.

use std::collections::{BTreeMap, HashSet};

use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

use crate::vcs::process::{self, Output, Run};
use crate::workspace::paths;

const LFS_POINTER_MAX_BYTES: u64 = 1024;
const LFS_GREP_BATCH: usize = 250;
/// Names and paths a big repository's tree lists; `run` keeps 1 MB otherwise.
const RECORDS_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Branches a move makes there for work that came from a subagent's own checkout.
pub const MOVED_BRANCH_PREFIX: &str = "t3code/moved/";

/// The checkout holds what another machine sent, and a repository can keep its hooks in the
/// working tree (a relative `core.hooksPath`), so no hook may run on it.
pub const NO_HOOKS_ARGS: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "submodule.recurse=false",
];

/// Git 2.55+ event-level switches that shut off hooks even from unseen conditional includes.
pub const HOOK_EVENT_DISABLES: [&str; 5] = [
    "hook.post-checkout.enabled",
    "hook.reference-transaction.enabled",
    "hook.post-merge.enabled",
    "hook.post-rewrite.enabled",
    "hook.post-index-change.enabled",
];

pub type Env = Vec<(String, String)>;
pub type Configs = IndexMap<String, String>;

/// A refused or failed step. The message is what the user reads; git's own reason is logged.
#[derive(Debug, Clone)]
pub struct GitError {
    pub message: String,
    pub timed_out: bool,
}

impl GitError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            timed_out: false,
        }
    }
}

pub type Result<T> = std::result::Result<T, GitError>;

pub fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(GitError::new(message))
}

pub fn io_step(step: &str, error: &std::io::Error) -> GitError {
    eprintln!("handoff-git step {step} failed: {error}");
    GitError::new(format!("git {step} failed."))
}

fn subcommand<'a>(args: &[&'a str]) -> &'a str {
    let mut index = 0;
    while index < args.len() {
        match args[index] {
            "-c" | "--git-dir" => index += 2,
            "--no-optional-locks" => index += 1,
            command => return command,
        }
    }
    "git"
}

#[derive(Default, Clone)]
pub struct Opts<'a> {
    pub env: &'a [(String, String)],
    pub lenient: bool,
    pub timeout_ms: Option<u64>,
    pub max_output: Option<usize>,
}

impl Opts<'_> {
    pub fn lenient() -> Self {
        Self {
            lenient: true,
            ..Self::default()
        }
    }
}

pub async fn git(cwd: &str, args: &[&str], opts: Opts<'_>) -> Result<Output> {
    let run = Run {
        env: opts.env.to_vec(),
        allow_non_zero_exit: opts.lenient,
        timeout_ms: Some(opts.timeout_ms.unwrap_or(120_000)),
        max_output_bytes: opts.max_output,
        ..Run::git("HandoffGit", cwd, args)
    };
    process::run(run).await.map_err(|error| {
        let step = subcommand(args);
        eprintln!("handoff-git step {step} failed: {}", error.message);
        GitError {
            message: format!("git {step} failed."),
            timed_out: error.tag() == "VcsProcessTimeoutError",
        }
    })
}

pub async fn out(cwd: &str, args: &[&str]) -> Result<String> {
    Ok(git(cwd, args, Opts::default())
        .await?
        .stdout
        .trim()
        .to_owned())
}

/// A path git prints, which may end in spaces of its own.
pub async fn out_path(cwd: &str, args: &[&str]) -> Result<String> {
    Ok(one_line(&git(cwd, args, Opts::default()).await?.stdout).to_owned())
}

pub fn one_line(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

pub async fn ok(cwd: &str, args: &[&str]) -> Result<bool> {
    Ok(git(cwd, args, Opts::lenient()).await?.exit_code == 0)
}

/// `streamNullRecords`: the NUL-separated records a command prints.
pub async fn records(cwd: &str, args: &[&str], env: &[(String, String)]) -> Result<Vec<String>> {
    let output = git(
        cwd,
        args,
        Opts {
            env,
            max_output: Some(RECORDS_MAX_BYTES),
            ..Opts::default()
        },
    )
    .await?;
    if output.stdout_truncated {
        return fail(format!("git {} failed.", subcommand(args)));
    }
    Ok(output
        .stdout
        .split('\0')
        .filter(|record| !record.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Each line `rev-list` prints, without keeping them: a remote's history can hold millions.
pub async fn rev_list(cwd: &str, args: &[&str], mut take: impl FnMut(&str)) -> Result<()> {
    let (lines, mut received) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut all = vec!["rev-list"];
    all.extend(args);
    let run = Run {
        timeout_ms: Some(120_000),
        max_output_bytes: Some(0),
        stdout_lines: Some(lines),
        ..Run::git("HandoffGit", cwd, &all)
    };
    let reading = async {
        while let Some(line) = received.recv().await {
            take(line.trim());
        }
    };
    let (ran, ()) = tokio::join!(process::run(run), reading);
    ran.map(|_| ()).map_err(|error| {
        eprintln!("handoff-git step rev-list failed: {}", error.message);
        GitError::new("git rev-list failed.")
    })
}

pub fn handoff_ref(handoff_id: &str, name: &str) -> String {
    format!("refs/t3code/handoff/{handoff_id}/{name}")
}

/// `withGitConfigs`: `entries` as git config, after whatever `GIT_CONFIG_COUNT` this server
/// inherited. A malformed count drops them; `NO_HOOKS_ARGS` still holds on argv then.
pub fn with_configs<'a>(
    mut env: Env,
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Env {
    let inherited = std::env::var("GIT_CONFIG_COUNT").unwrap_or_default();
    let mut count: usize = match inherited.trim_start().trim_start_matches('+') {
        "" => 0,
        count => match count.parse() {
            Ok(count) => count,
            Err(_) => return env,
        },
    };
    for (key, value) in entries {
        env.push((format!("GIT_CONFIG_KEY_{count}"), key.to_owned()));
        env.push((format!("GIT_CONFIG_VALUE_{count}"), value.to_owned()));
        count += 1;
    }
    env.push(("GIT_CONFIG_COUNT".to_owned(), count.to_string()));
    env
}

/// The configs that keep every hook off: the ones git knows by event, then `disables`.
pub fn hook_configs(disables: &Configs) -> Configs {
    let mut configs: Configs = HOOK_EVENT_DISABLES
        .iter()
        .map(|key| ((*key).to_owned(), "false".to_owned()))
        .collect();
    configs.extend(disables.iter().map(|(k, v)| (k.clone(), v.clone())));
    configs
}

pub fn no_hooks_env(disables: &Configs, base: Env, extra: &[(&str, &str)]) -> Env {
    let configs = hook_configs(disables);
    with_configs(
        base,
        std::iter::once(("core.hooksPath", "/dev/null"))
            .chain(configs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .chain(extra.iter().copied()),
    )
}

/// `readConfiguredHookDisables`: a switch-off for every hook git's config names at `cwd`.
pub async fn configured_hook_disables(
    cwd: &str,
    git_dir: Option<&str>,
    remote_url: Option<&str>,
) -> Result<Configs> {
    static KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)^hook\.(.+)\.(command|event|enabled)$").expect("valid"));
    let url = remote_url.map(|url| format!("remote.origin.url={url}"));
    let mut args = Vec::new();
    if let Some(git_dir) = git_dir {
        args.extend(["--git-dir", git_dir]);
    }
    if let Some(url) = &url {
        args.extend(["-c", url]);
    }
    args.extend([
        "config",
        "--null",
        "--get-regexp",
        r"^hook\..+\.(command|event|enabled)$",
    ]);
    let unreadable = || GitError::new("Could not read Git hook configuration.");
    let run = Run {
        allow_non_zero_exit: true,
        timeout_ms: Some(120_000),
        unset_env: &["GIT_CONFIG"],
        ..Run::git("HandoffGit", cwd, &args)
    };
    let listed = process::run(run).await.map_err(|error| {
        eprintln!("handoff-git step config failed: {}", error.message);
        GitError::new("git config failed.")
    })?;
    if listed.exit_code == 1 && listed.stdout.is_empty() {
        return Ok(Configs::new());
    }
    if listed.exit_code != 0 || listed.stdout_truncated {
        return Err(unreadable());
    }
    let mut disables = Configs::new();
    for record in listed
        .stdout
        .split('\0')
        .filter(|record| !record.is_empty())
    {
        let key = record.split_once('\n').map_or(record, |(key, _)| key);
        let name = KEY.captures(key).ok_or_else(unreadable)?;
        disables.insert(format!("hook.{}.enabled", &name[1]), "false".to_owned());
    }
    Ok(disables)
}

/// `listTreeGitlinks`: each submodule path in a tree with the commit it is pinned to.
pub async fn tree_gitlinks(repo: &str, tree: &str) -> Result<IndexMap<String, String>> {
    let entries = records(repo, &["ls-tree", "-r", "-z", "--full-tree", tree], &[]).await?;
    Ok(entries
        .iter()
        .filter(|entry| entry.starts_with("160000 "))
        .filter_map(|entry| {
            let (header, path) = entry.split_once('\t')?;
            let sha = header.split(' ').nth(2)?;
            (!sha.is_empty() && !path.is_empty()).then(|| (path.to_owned(), sha.to_owned()))
        })
        .collect())
}

#[derive(Debug, Clone)]
pub struct Declaration {
    pub name: String,
    pub path: String,
    /// The declared URL, or why the declaration cannot be used.
    pub url: std::result::Result<String, String>,
}

fn has_control_chars(text: &str) -> bool {
    text.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
}

fn is_git_metadata(segment: &str) -> bool {
    segment
        .trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case(".git")
}

fn normalize_submodule_path(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.starts_with('/') || raw.contains('\\') || has_control_chars(raw) {
        return None;
    }
    let mut segments = Vec::new();
    for segment in raw.split('/').filter(|s| !matches!(*s, "" | ".")) {
        if segment == ".." || is_git_metadata(segment) {
            return None;
        }
        segments.push(segment);
    }
    (!segments.is_empty()).then(|| segments.join("/"))
}

fn is_safe_submodule_name(name: &str) -> bool {
    !name.is_empty()
        && !has_control_chars(name)
        && !name.contains('\\')
        && name
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | "..") && !is_git_metadata(segment))
}

pub fn is_safe_submodule_url(url: &str) -> bool {
    !url.is_empty() && !url.starts_with('-') && !has_control_chars(url)
}

/// `readGitmodules`: the submodules `rev` declares, by checkout path.
pub async fn gitmodules(repo: &str, rev: &str) -> Result<IndexMap<String, Declaration>> {
    static KEY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)^submodule\.(.+)\.(path|url)$").expect("valid"));
    let entry = git(
        repo,
        &["ls-tree", "-z", "--full-tree", rev, "--", ".gitmodules"],
        Opts::default(),
    )
    .await?
    .stdout;
    if entry.is_empty() {
        return Ok(IndexMap::new());
    }
    if !entry.starts_with("100644 blob ") && !entry.starts_with("100755 blob ") {
        return fail(".gitmodules must be a regular file.");
    }
    let listed = git(
        repo,
        &[
            "config",
            "--null",
            "--blob",
            &format!("{rev}:.gitmodules"),
            "--get-regexp",
            r"^submodule\..*\.(path|url)$",
        ],
        Opts::lenient(),
    )
    .await?;
    if listed.exit_code == 1 && listed.stdout.is_empty() {
        return Ok(IndexMap::new());
    }
    if listed.exit_code != 0 || listed.stdout_truncated {
        return fail("Could not read .gitmodules.");
    }
    let mut by_name: IndexMap<String, (Option<String>, Option<String>)> = IndexMap::new();
    for record in listed.stdout.split('\0') {
        let Some((key, value)) = record.split_once('\n') else {
            continue;
        };
        let Some(matched) = KEY.captures(key) else {
            continue;
        };
        let entry = by_name.entry(matched[1].to_owned()).or_default();
        let slot = if &matched[2] == "path" {
            &mut entry.0
        } else {
            &mut entry.1
        };
        *slot = Some(value.to_owned());
    }
    let mut by_path = IndexMap::new();
    for (name, (path, url)) in by_name {
        let Some(path) = path else { continue };
        let Some(path) = normalize_submodule_path(&path) else {
            return fail(format!(
                "Submodule {name} has an invalid path in .gitmodules."
            ));
        };
        let url = if by_path.contains_key(&path) {
            Err(format!(
                "Submodule {path} is declared more than once in .gitmodules."
            ))
        } else if !is_safe_submodule_name(&name) {
            Err(format!(
                "Submodule {path} has an invalid name in .gitmodules."
            ))
        } else {
            url.filter(|url| is_safe_submodule_url(url))
                .ok_or_else(|| missing_url(&path))
        };
        by_path.insert(path.clone(), Declaration { name, path, url });
    }
    Ok(by_path)
}

fn missing_url(path: &str) -> String {
    format!("Submodule {path} in .gitmodules is missing a valid URL.")
}

impl Declaration {
    pub fn valid_url(&self) -> Result<&str> {
        self.url
            .as_deref()
            .map_err(|reason| GitError::new(reason.clone()))
    }
}

fn is_relative_url(url: &str) -> bool {
    url.starts_with("./") || url.starts_with("../")
}

/// `resolveRelativeSubmoduleUrl`.
pub fn resolve_url(base: Option<&str>, raw: &str, repo_root: Option<&str>) -> Option<String> {
    static SCHEME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9+.-]*://").expect("valid"));
    static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^/\\]+:").expect("valid"));
    static DRIVE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z]:[/\\]").expect("valid"));
    if !is_relative_url(raw) {
        return Some(raw.to_owned());
    }
    let base = base?;
    if SCHEME.is_match(base) {
        let base = if base.ends_with('/') {
            base.to_owned()
        } else {
            format!("{base}/")
        };
        return Some(url::Url::parse(&base).ok()?.join(raw).ok()?.to_string());
    }
    if SCP.is_match(base) && !DRIVE.is_match(base) {
        let (host, path) = base.split_once(':')?;
        let absolute = path.starts_with('/');
        let mut segments: Vec<&str> = path
            .split('/')
            .filter(|s| !matches!(*s, "" | "."))
            .collect();
        for segment in raw.split('/').filter(|s| !matches!(*s, "" | ".")) {
            if segment != ".." {
                segments.push(segment);
            } else if segments.pop().is_none() && !absolute {
                return None;
            }
        }
        let joined = segments.join("/");
        return if absolute {
            Some(format!("{host}:/{joined}"))
        } else {
            (!joined.is_empty()).then(|| format!("{host}:{joined}"))
        };
    }
    let base = repo_root.map_or_else(|| base.to_owned(), |root| paths::resolve(&[root, base]));
    Some(paths::resolve(&[&base, raw]))
}

/// `resolveDeclaredUrl`.
pub fn declared_url(
    base: Option<&str>,
    raw: &str,
    display: &str,
    repo_root: Option<&str>,
) -> Result<String> {
    if is_relative_url(raw) && base.is_none() {
        return fail(format!(
            "Submodule {display} uses a relative URL, but this repository has no remote configured."
        ));
    }
    resolve_url(base, raw, repo_root)
        .filter(|url| is_safe_submodule_url(url))
        .ok_or_else(|| GitError::new(format!("Submodule {display} has an invalid URL.")))
}

/// `lfsPointerBlobs`. Only blobs under the pointer limit are read: grepping the whole tree costs
/// seconds of CPU and gigabytes of memory on a repository with large binaries.
pub async fn lfs_pointers(repo: &str, tree: &str) -> Result<HashSet<String>> {
    let entries = records(
        repo,
        &["ls-tree", "-r", "-l", "-z", "--full-tree", tree],
        &[],
    )
    .await?;
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for entry in &entries {
        let Some((header, _)) = entry.split_once('\t') else {
            continue;
        };
        let mut fields = header.split(' ').filter(|field| !field.is_empty()).skip(1);
        if let (Some("blob"), Some(oid), Some(size)) = (fields.next(), fields.next(), fields.next())
            && size
                .parse::<u64>()
                .is_ok_and(|size| size < LFS_POINTER_MAX_BYTES)
            && seen.insert(oid)
        {
            candidates.push(oid);
        }
    }
    let mut pointers = HashSet::new();
    for batch in candidates.chunks(LFS_GREP_BATCH) {
        let mut args = vec![
            "grep",
            "--name-only",
            "-z",
            "--all-match",
            "--extended-regexp",
            "-e",
            "^version https://(git-lfs[.]github[.]com|hawser[.]github[.]com)/spec/v1\r?$",
            "-e",
            "^oid sha256:[0-9a-f]{64}\r?$",
            "-e",
            "^size [0-9]+\r?$",
        ];
        args.extend(batch);
        args.push("--");
        let found = git(repo, &args, Opts::lenient()).await?;
        if found.exit_code > 1 || found.stdout_truncated {
            return fail("The checkout could not be checked for Git LFS files.");
        }
        pointers.extend(
            found
                .stdout
                .split('\0')
                .filter(|blob| !blob.is_empty())
                .map(str::to_owned),
        );
    }
    Ok(pointers)
}

/// A submodule is cloned there under its own LFS settings, which a move does not vet.
pub async fn require_no_lfs(repo: &str, tree: &str) -> Result<()> {
    if lfs_pointers(repo, tree).await?.is_empty() {
        Ok(())
    } else {
        fail("Thread moves do not support Git LFS files inside submodules.")
    }
}

pub async fn remote_url(repo: &str, name: &str) -> Result<Option<String>> {
    let answer = git(repo, &["remote", "get-url", name], Opts::lenient()).await?;
    let url = answer.stdout.trim();
    Ok((answer.exit_code == 0 && !url.is_empty()).then(|| url.to_owned()))
}

/// The remote `branch.<name>.remote` names.
pub async fn configured_remote(repo: &str, branch: Option<&str>) -> Result<Option<String>> {
    let Some(branch) = branch else {
        return Ok(None);
    };
    let key = format!("branch.{branch}.remote");
    let answer = git(repo, &["config", "--get", &key], Opts::lenient()).await?;
    let name = answer.stdout.trim();
    Ok((answer.exit_code == 0 && !name.is_empty()).then(|| name.to_owned()))
}

/// The first of `names` that has a URL, with it.
pub async fn first_remote(
    repo: &str,
    names: [Option<String>; 2],
) -> Result<Option<(String, String)>> {
    for name in names.into_iter().flatten() {
        if let Some(url) = remote_url(repo, &name).await? {
            return Ok(Some((name, url)));
        }
    }
    Ok(None)
}

/// `resolveDestinationSubmoduleMode`: the project's saved setting, else what this checkout's own
/// HEAD says, so incoming content cannot override it.
pub async fn submodule_mode(repo: &str, saved: Option<&str>) -> String {
    if let Some(saved) = saved {
        return saved.to_owned();
    }
    let file = git(repo, &["show", "HEAD:t3.json"], Opts::lenient()).await;
    file.ok()
        .filter(|file| file.exit_code == 0 && !file.stdout_truncated)
        .and_then(|file| serde_json::from_str::<Value>(&file.stdout).ok())
        .and_then(|file| file["worktreeSubmodules"].as_str().map(str::to_owned))
        .filter(|mode| matches!(mode.as_str(), "recursive" | "top-level" | "none"))
        .unwrap_or_else(|| "recursive".to_owned())
}

/// The gitlinks and unfinished merges of an index (`listIndexGitlinks`).
#[derive(Default)]
pub struct IndexLinks {
    pub staged: BTreeMap<String, String>,
    pub unmerged: std::collections::BTreeSet<String>,
    pub unmerged_files: std::collections::BTreeSet<String>,
    /// An entry hides its edits (`assume-unchanged`, `skip-worktree`).
    pub flagged: bool,
}

pub async fn index_gitlinks(repo: &str, env: &[(String, String)]) -> Result<IndexLinks> {
    let mut links = IndexLinks::default();
    let args = ["ls-files", "-v", "--stage", "-z", "--full-name"];
    for record in records(repo, &args, env).await? {
        links.flagged |= !record.starts_with('H');
        let Some((header, path)) = record.get(2..).and_then(|entry| entry.split_once('\t')) else {
            continue;
        };
        let mut fields = header.split(' ');
        let (Some(mode), Some(sha), Some(stage)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        match (mode, stage) {
            ("160000", "0") => {
                links.staged.insert(path.to_owned(), sha.to_owned());
            }
            ("160000", _) => {
                links.unmerged.insert(path.to_owned());
            }
            (_, "0") => {}
            _ => {
                links.unmerged_files.insert(path.to_owned());
            }
        }
    }
    Ok(links)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_submodule_urls_resolve_against_every_kind_of_remote() {
        let resolve = |base: &str, raw: &str| resolve_url(Some(base), raw, Some("/repo"));
        for (base, raw, expected) in [
            (
                "https://h.test/a/b.git",
                "../c.git",
                Some("https://h.test/a/c.git"),
            ),
            ("git@h.test:a/b.git", "../c.git", Some("git@h.test:a/c.git")),
            (
                "git@h.test:/a/b.git",
                "../../../c.git",
                Some("git@h.test:/c.git"),
            ),
            ("git@h.test:b.git", "../../c.git", None),
            ("../remote", "../c", Some("/c")),
            ("/srv/a", "./c", Some("/srv/a/c")),
        ] {
            assert_eq!(resolve(base, raw).as_deref(), expected, "{base} {raw}");
        }
        assert_eq!(resolve_url(None, "../c", None), None);
    }

    #[test]
    fn a_submodule_path_never_reaches_git_metadata_or_a_parent() {
        assert_eq!(normalize_submodule_path("./a//b/"), Some("a/b".into()));
        for unsafe_path in ["", "/a", "a/../b", "a/.GIT. /b", "a\\b", "a\nb", "."] {
            assert_eq!(
                normalize_submodule_path(unsafe_path),
                None,
                "{unsafe_path:?}"
            );
        }
        assert!(is_safe_submodule_name("deps/lib"));
        for unsafe_name in ["", "../x", "a/.git/b", "/a", "a/", "a\\b"] {
            assert!(!is_safe_submodule_name(unsafe_name), "{unsafe_name:?}");
        }
    }
}
