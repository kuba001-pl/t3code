//! The source clone `TriageService` starts for a session (`apps/server/src/triage/TriageService.ts`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use super::text::{Located, SourceClone};
use crate::vcs::driver::{self, Opts};

const REPOSITORY_URL: &str = "https://github.com/pingdotgg/t3code";

// No tty: a credential prompt would hang until the timeout, so git must fail instead. An empty
// GIT_ASKPASS also skips core.askPass and SSH_ASKPASS helpers.
fn git_env() -> Vec<(String, String)> {
    vec![
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("GIT_ASKPASS".into(), String::new()),
        ("LANGUAGE".into(), "C".into()),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub reference: String,
    pub commit: String,
}

/// Picks the release tag for `version`, or `main` when the build has no tag.
pub fn pick_source_ref(ls_remote_output: &str, version: &str) -> Option<Source> {
    let commits: HashMap<&str, &str> = ls_remote_output
        .split('\n')
        .filter_map(|line| {
            let mut fields = line.trim().split('\t');
            match (fields.next(), fields.next(), fields.next()) {
                (Some(commit), Some(reference), None) => Some((reference, commit)),
                _ => None,
            }
        })
        .collect();
    let tag = format!("v{version}");
    // Annotated tags list the tag object first and the commit as `^{}`.
    let tag_commit = commits
        .get(format!("refs/tags/{tag}^{{}}").as_str())
        .or_else(|| commits.get(format!("refs/tags/{tag}").as_str()));
    if let Some(commit) = tag_commit {
        return Some(Source {
            reference: tag,
            commit: (*commit).to_owned(),
        });
    }
    commits.get("refs/heads/main").map(|commit| Source {
        reference: "main".into(),
        commit: (*commit).to_owned(),
    })
}

// Release tags never move, so one lookup serves every later session.
static RELEASE_SOURCE: Mutex<Option<Source>> = Mutex::new(None);
// Commits with a clone running, so sessions started meanwhile share it.
static CLONING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
// Source caches whose half-finished clones from a previous process are already removed.
static CLEANED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

fn staging_dir(source_dir: &Path) -> PathBuf {
    let mut name = source_dir.as_os_str().to_owned();
    name.push("-staging");
    PathBuf::from(name)
}

async fn run_git(
    operation: &str,
    cwd: &Path,
    args: &[&str],
    timeout_ms: u64,
) -> Result<String, String> {
    driver::exec(
        &format!("TriageService.{operation}"),
        &cwd.to_string_lossy(),
        args,
        Opts {
            timeout_ms: Some(timeout_ms),
            env: git_env(),
            ..Opts::default()
        },
    )
    .await
    .map(|output| output.stdout)
    .map_err(|error| error.message())
}

async fn resolve_source(source_dir: &Path, version: &str) -> Result<Option<Source>, String> {
    if let Some(source) = RELEASE_SOURCE.lock().expect("not poisoned").clone() {
        return Ok(Some(source));
    }
    let tag = format!("refs/tags/v{version}");
    let peeled = format!("{tag}^{{}}");
    let listed = run_git(
        "resolveSourceRef",
        source_dir,
        &[
            "ls-remote",
            REPOSITORY_URL,
            &tag,
            &peeled,
            "refs/heads/main",
        ],
        // Triage still starts without source; a dead network should not stall it.
        5_000,
    )
    .await?;
    let source = pick_source_ref(&listed, version);
    if let Some(source) = source.as_ref().filter(|source| source.reference != "main") {
        *RELEASE_SOURCE.lock().expect("not poisoned") = Some(source.clone());
    }
    Ok(source)
}

/// Fetches the exact commit `ls-remote` resolved, so the folder the session names is the one that
/// appears even when main moves meanwhile.
async fn clone_source(source_dir: PathBuf, commit: String) -> Result<(), String> {
    let staging_root = staging_dir(&source_dir);
    let staging = staging_root.join(format!("clone-{}", uuid::Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&staging)
        .await
        .map_err(|error| error.to_string())?;
    let directory = source_dir.join(&commit);
    let result = async {
        run_git("initSource", &staging, &["init", "--quiet"], 10_000).await?;
        run_git(
            "addSourceRemote",
            &staging,
            &["remote", "add", "origin", REPOSITORY_URL],
            10_000,
        )
        .await?;
        run_git(
            "fetchSource",
            &staging,
            &[
                "fetch",
                "--depth",
                "1",
                "--filter=blob:none",
                "origin",
                &commit,
            ],
            600_000,
        )
        .await?;
        run_git(
            "checkoutSource",
            &staging,
            &["checkout", "--quiet", "FETCH_HEAD"],
            600_000,
        )
        .await?;
        match tokio::fs::rename(&staging, &directory).await {
            Ok(()) => Ok(()),
            // A concurrent session cloned the same commit first; keep theirs.
            Err(_) if tokio::fs::try_exists(&directory).await.unwrap_or(false) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
    .await;
    // Gone after a successful rename; otherwise a failed or losing clone.
    let _ = tokio::fs::remove_dir_all(&staging).await;
    result
}

/// `startSourceClone`; the error is the reason a `failed` clone reports.
pub async fn start_source_clone(base_dir: &Path, version: &str) -> SourceClone {
    match try_start(base_dir, version).await {
        Ok(clone) => clone,
        Err(reason) => SourceClone::Failed {
            server_version: version.to_owned(),
            reason,
        },
    }
}

async fn try_start(base_dir: &Path, version: &str) -> Result<SourceClone, String> {
    let source_dir = base_dir.join("source");
    let first_use = CLEANED
        .lock()
        .expect("not poisoned")
        .insert(source_dir.clone());
    if first_use {
        let _ = tokio::fs::remove_dir_all(staging_dir(&source_dir)).await;
    }
    tokio::fs::create_dir_all(&source_dir)
        .await
        .map_err(|error| error.to_string())?;
    let Some(source) = resolve_source(&source_dir, version).await? else {
        return Ok(SourceClone::Failed {
            server_version: version.to_owned(),
            reason: "the repository listed neither the release tag nor main.".into(),
        });
    };
    let directory = source_dir.join(&source.commit);
    let located = Located {
        directory: directory.to_string_lossy().into_owned(),
        reference: source.reference.clone(),
        commit: source.commit.clone(),
        server_version: version.to_owned(),
    };
    if tokio::fs::try_exists(&directory).await.unwrap_or(false) {
        // Our clones appear only when complete, but an agent may have cloned here by hand and
        // stopped partway. Without its own .git, rev-parse would read a parent repository.
        let head = if tokio::fs::try_exists(directory.join(".git"))
            .await
            .unwrap_or(false)
        {
            run_git("checkSource", &directory, &["rev-parse", "HEAD"], 10_000)
                .await
                .map(|stdout| stdout.trim().to_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        return Ok(if head == source.commit {
            SourceClone::Cloned(located)
        } else {
            SourceClone::Failed {
                server_version: version.to_owned(),
                reason: format!(
                    "{} exists but is not a complete checkout of {}. Remove it first.",
                    located.directory, source.commit
                ),
            }
        });
    }
    let first = CLONING
        .lock()
        .expect("not poisoned")
        .insert(directory.clone());
    if first {
        let commit = source.commit;
        // Clones outlive the request that started them: a fresh clone takes tens of seconds.
        tokio::spawn(async move {
            if let Err(error) = clone_source(source_dir, commit).await {
                eprintln!("triage source clone failed: {error}");
            }
            CLONING.lock().expect("not poisoned").remove(&directory);
        });
    }
    Ok(SourceClone::Cloning(located))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG_OBJECT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TAG_COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn pick(output: &str) -> Option<(String, String)> {
        pick_source_ref(output, "0.0.42").map(|source| (source.reference, source.commit))
    }

    #[test]
    fn prefers_the_peeled_tag_commit() {
        let output = format!(
            "{TAG_OBJECT}\trefs/tags/v0.0.42\n{TAG_COMMIT}\trefs/tags/v0.0.42^{{}}\n{MAIN}\trefs/heads/main\n"
        );
        assert_eq!(pick(&output), Some(("v0.0.42".into(), TAG_COMMIT.into())));
    }

    #[test]
    fn lightweight_tags_use_their_own_commit() {
        let output = format!("{TAG_COMMIT}\trefs/tags/v0.0.42\n{MAIN}\trefs/heads/main\n");
        assert_eq!(pick(&output), Some(("v0.0.42".into(), TAG_COMMIT.into())));
    }

    #[test]
    fn falls_back_to_main_without_a_tag() {
        let output = format!("{MAIN}\trefs/heads/main\n");
        assert_eq!(pick(&output), Some(("main".into(), MAIN.into())));
    }

    #[test]
    fn nothing_listed_is_none() {
        assert_eq!(pick(""), None);
        assert_eq!(pick("garbage without tabs\n"), None);
        assert_eq!(pick("a\tb\tc\n"), None);
    }
}
