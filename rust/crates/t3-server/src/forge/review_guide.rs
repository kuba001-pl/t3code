//! `PullRequestReviewGuideService`: a guided tour of a pull request, written by a coding agent that
//! reads its head in a scratch checkout.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::pr_details as details;
use super::pr_reads::Ref;
use crate::SharedState;
use crate::provider::text_generation::TextRequest;

mod text;

const NOT_WRITTEN: &str = "The review guide could not be written.";

/// `pullRequestsReviewGuide`: the stored guide and the current head (`PullRequestReviewGuideService.get`).
pub(crate) async fn get(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let key = guide_key(state, reference).await?;
    let (guide, detail) = tokio::join!(
        stored_guide(state, &key),
        super::pr_detail::detail(state, reference)
    );
    let guide = guide?;
    let detail = detail?;
    let run_key = format!("{}/{}#{}", key.host, key.repository, key.number);
    let run = guides()
        .runs
        .lock()
        .expect("guide runs")
        .get(&run_key)
        .cloned()
        .unwrap_or(Value::Null);
    Ok(json!({
        "guide": guide,
        "run": run,
        "currentHeadSha": detail["headSha"].as_str(),
    }))
}

async fn guide_key(state: &SharedState, reference: &Ref) -> Result<super::pr_linked::Key, Value> {
    let identity = super::pr_linked::project_identity(state, &reference.project_id).await;
    let key = identity.as_ref().and_then(|identity| {
        super::pr_linked::sync_key(
            reference.host.as_deref(),
            &reference.repository,
            reference.number,
            identity.as_ref(),
        )
    });
    key.ok_or_else(|| {
        details::operation_error(
            "reviewGuide",
            "Could not identify this pull request's host.",
        )
    })
}

async fn stored_guide(state: &SharedState, key: &super::pr_linked::Key) -> Result<Value, Value> {
    let (host, repository, number) = (key.host.clone(), key.repository.clone(), key.number as i64);
    let row = state
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT guide_json FROM pull_request_review_guides
                 WHERE host = ?1 AND repository = ?2 AND number = ?3",
            )?;
            let mut rows = statement.query(rusqlite::params![host, repository, number])?;
            Ok(match rows.next()? {
                Some(row) => Some(row.get::<_, String>(0)?),
                None => None,
            })
        })
        .await
        .map_err(|_| {
            details::operation_error("reviewGuide", "Could not read the stored review guide.")
        })?;
    Ok(row
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or(Value::Null))
}

/// `PullRequestReviewGuideService.generate`: starts writing a guide unless one for this head runs.
pub(crate) async fn generate(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let operation = "generateReviewGuide";
    let settings = crate::forge::settings(state);
    if settings["reviewGuidesEnabled"] != json!(true) {
        return Err(details::operation_error(
            operation,
            "Review guides are off. Turn them on in Settings → Source control & issues.",
        ));
    }
    let key = guide_key(state, reference).await?;
    let identity = super::pr_linked::project_identity(state, &reference.project_id)
        .await
        .flatten();
    let Some(locator) = identity.and_then(|identity| own_locator(&identity, &key)) else {
        return Err(details::operation_error(
            operation,
            "Guides are written from this project's checkout, and this pull request is in another repository. Write it from a project that is a checkout of that repository.",
        ));
    };
    super::pull_requests::invalidate_ref(state, reference).await;
    let (detail, stored) = tokio::join!(
        super::pr_detail::detail(state, reference),
        stored_guide(state, &key)
    );
    let detail = detail?;
    let Some(head) = detail["headSha"].as_str().map(str::to_owned) else {
        return Err(details::operation_error(
            operation,
            "This host did not report the pull request's head commit.",
        ));
    };
    let stored = stored.unwrap_or(Value::Null);
    let running = json!({"_tag": "Running", "headSha": head, "startedAt": crate::time::now_iso()});
    let run_key = format!("{}/{}#{}", key.host, key.repository, key.number);
    // Claim with the head read again, so a stale click cannot replace a newer head's run.
    let latest = super::pr_detail::detail(state, reference).await?;
    if latest["headSha"].as_str() != Some(head.as_str()) {
        return Err(details::operation_error(
            operation,
            "The pull request changed while the guide was starting. Try again.",
        ));
    }
    {
        let mut runs = guides().runs.lock().expect("guide runs");
        if let Some(existing) = runs
            .get(&run_key)
            .filter(|run| run["_tag"] == "Running" && run["headSha"] == head.as_str())
        {
            return Ok(json!({
                "guide": stored,
                "run": existing,
                "currentHeadSha": head,
                "started": false,
            }));
        }
        runs.insert(run_key.clone(), running.clone());
    }
    let (task_state, task_reference, task_running) =
        (state.clone(), reference.clone(), running.clone());
    let mut tasks = guides().tasks.lock().expect("guide tasks");
    while tasks.try_join_next().is_some() {}
    tasks.spawn(async move {
        let written = write(&task_state, &task_reference, &locator, &detail).await;
        if *guides().stopping.borrow() {
            return;
        }
        let guide = match written {
            Ok(guide) => put(&task_state, key, &run_key, &task_running, guide).await,
            Err(detail) => Err(detail),
        };
        let mut runs = guides().runs.lock().expect("guide runs");
        if runs.get(&run_key) != Some(&task_running) {
            return;
        }
        match guide {
            Ok(()) => runs.remove(&run_key),
            Err(detail) => runs.insert(
                run_key,
                json!({
                    "_tag": "Failed",
                    "headSha": task_running["headSha"],
                    "failedAt": crate::time::now_iso(),
                    "detail": detail,
                }),
            ),
        };
    });
    Ok(json!({"guide": stored, "run": running, "currentHeadSha": head, "started": true}))
}

/// What `PullRequestReviewGuideService` holds.
struct Guides {
    /// The runs by pull request; finished ones are dropped and failed ones kept.
    runs: Mutex<HashMap<String, Value>>,
    tasks: Mutex<JoinSet<()>>,
    stopping: watch::Sender<bool>,
}

fn guides() -> &'static Guides {
    static GUIDES: OnceLock<Guides> = OnceLock::new();
    GUIDES.get_or_init(|| Guides {
        runs: Mutex::default(),
        tasks: Mutex::default(),
        stopping: watch::Sender::new(false),
    })
}

/// Stops the guides being written, so none leaves its checkout in a project's repository.
pub(crate) async fn shutdown() {
    guides().stopping.send_replace(true);
    let tasks = std::mem::take(&mut *guides().tasks.lock().expect("guide tasks"));
    tasks.join_all().await;
}

/// `requireOwnRepository`: where the project's checkout reaches the pull request's repository,
/// itself or the fork its `origin` is.
fn own_locator(identity: &Value, key: &super::pr_linked::Key) -> Option<Value> {
    let wanted = format!("{}/{}", key.host, key.repository);
    if identity["canonicalKey"] == wanted.as_str() {
        return Some(identity["locator"].clone());
    }
    let origin = &identity["origin"];
    let host = identity["canonicalKey"].as_str()?.split('/').next();
    (origin["canonicalKey"] == wanted.as_str()
        && origin["remoteUrl"].is_string()
        && host == Some(key.host.as_str()))
    .then(|| {
        json!({
            "source": "git-remote",
            "remoteName": "origin",
            "remoteUrl": origin["remoteUrl"],
        })
    })
}

/// Stores the guide unless a newer head's run took over.
async fn put(
    state: &SharedState,
    key: super::pr_linked::Key,
    run_key: &str,
    running: &Value,
    guide: Value,
) -> Result<(), String> {
    if guides().runs.lock().expect("guide runs").get(run_key) != Some(running) {
        return Ok(());
    }
    let json = guide.to_string();
    state
        .write(move |connection| {
            connection.execute(
                "INSERT INTO pull_request_review_guides (host, repository, number, guide_json)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (host, repository, number) DO UPDATE SET guide_json = excluded.guide_json",
                rusqlite::params![key.host, key.repository, key.number as i64, json],
            )
        })
        .await
        .map(drop)
        .map_err(|error| {
            eprintln!("review guide: not stored: {error}");
            NOT_WRITTEN.to_owned()
        })
}

/// `PullRequestReviewGuideService.write`: a coding agent reads the head in a scratch checkout and
/// answers with the tour. `Err` is the failure's detail.
async fn write(
    state: &SharedState,
    reference: &Ref,
    locator: &Value,
    detail: &Value,
) -> Result<Value, String> {
    let (activity, stack) = tokio::join!(
        super::pr_activity::activity(state, reference),
        super::pr_reads::stack(state, reference)
    );
    let activity = activity.map_err(|error| failure_detail(&error))?;
    let stack = stack.unwrap_or(Value::Null);
    let settings = state.host.settings.get_hydrated();
    let selection =
        crate::vcs::writer::review_guide_selection(state, &settings, &reference.project_id);
    let instructions = crate::orchestration::workspace::project_setting(
        &settings,
        &reference.project_id,
        "reviewGuideInstructions",
    )
    .and_then(|text| text.as_str().map(str::to_owned))
    .unwrap_or_default();
    let project = super::pull_requests::project_rows(
        state,
        Some(std::slice::from_ref(&reference.project_id)),
    )
    .await
    .into_iter()
    .next()
    .ok_or(NOT_WRITTEN)?;
    let root = project.workspace_root;
    let head = detail["headSha"].as_str().unwrap_or_default();
    let mut scratch = Scratch::new(&root);
    let writing = async {
        let checkout = checkout_head(
            &root,
            &state.config.base_dir.join("worktrees"),
            locator,
            detail,
            head,
            &stack,
            &mut scratch,
        )
        .await?;
        let request = TextRequest {
            operation: "generateReviewGuide",
            cwd: checkout.path.clone(),
            prompt: text::prompt(
                detail,
                &activity,
                &checkout.base,
                &checkout.layers,
                &instructions,
            ),
            schema: text::SCHEMA.to_owned(),
            accepts: text::accepts,
            selection: selection.clone(),
            project_id: reference.project_id.clone(),
            attachments: Vec::new(),
            investigates_for: Some(root.clone().into()),
        };
        tokio::try_join!(
            state.orchestrator.providers.generate(request),
            read_change(&checkout.path, &checkout.base),
        )
    };
    let mut stopping = guides().stopping.subscribe();
    let generated = tokio::select! {
        generated = writing => generated,
        _ = stopping.wait_for(|stopping| *stopping) => Err(NOT_WRITTEN.to_owned()),
    };
    scratch.remove().await;
    let (guide, change) = generated?;
    let stops = text::normalize(&guide, &change).ok_or(NOT_WRITTEN)?;
    Ok(json!({
        "headSha": head,
        "generatedAt": crate::time::now_iso(),
        "modelSelection": selection,
        "stops": stops,
    }))
}

fn failure_detail(error: &Value) -> String {
    error["detail"].as_str().unwrap_or(NOT_WRITTEN).to_owned()
}

/// What a run leaves in the project's repository until it is done.
struct Scratch {
    root: String,
    base_ref: Option<String>,
    directory: Option<tempfile::TempDir>,
    worktree: Option<String>,
}

impl Scratch {
    fn new(root: &str) -> Self {
        Self {
            root: root.to_owned(),
            base_ref: None,
            directory: None,
            worktree: None,
        }
    }

    async fn remove(self) {
        if let Some(path) = &self.worktree
            && let Err(error) = crate::vcs::refs::remove_worktree(&self.root, path, true).await
        {
            eprintln!(
                "review guide: scratch checkout not removed: {}",
                error.detail
            );
        }
        drop(self.directory);
        if let Some(base_ref) = &self.base_ref {
            let args = ["update-ref", "-d", base_ref.as_str()];
            let operation = "PullRequestReviewGuideService.dropBaseRef";
            if let Err(error) = guide_git(operation, &self.root, &args, None).await {
                eprintln!("review guide: base ref not dropped: {error}");
            }
        }
    }
}

/// The change checked out for the agent.
struct Checkout {
    path: String,
    /// Where the change leaves its base branch.
    base: String,
    layers: Vec<text::Layer>,
}

/// `readChange`: the changed files and their hunks.
async fn read_change(cwd: &str, base: &str) -> Result<text::Change, String> {
    let range = format!("{base}...HEAD");
    let diff = async |args: &[&str]| {
        let mut all = vec![
            "-c",
            "core.quotePath=false",
            "diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        all.extend(args);
        all.push(&range);
        let opts = crate::vcs::driver::Opts {
            timeout_ms: Some(60_000),
            max_output_bytes: Some(64 * 1024 * 1024),
            ..Default::default()
        };
        crate::vcs::driver::exec("PullRequestReviewGuideService.readChange", cwd, &all, opts)
            .await
            .map(|out| out.stdout)
            .map_err(|error| error.detail)
    };
    let (names, patch) = tokio::try_join!(
        diff(&["--name-only", "-z"]),
        diff(&[
            "--unified=0",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv"
        ]),
    )?;
    Ok(text::parse_change(&names, &patch))
}

async fn guide_git(
    operation: &str,
    cwd: &str,
    args: &[&str],
    timeout_ms: Option<u64>,
) -> Result<String, String> {
    let opts = crate::vcs::driver::Opts {
        timeout_ms,
        ..Default::default()
    };
    crate::vcs::driver::exec(operation, cwd, args, opts)
        .await
        .map(|out| out.stdout)
        .map_err(|error| error.detail)
}

/// `PullRequestReviewGuideService.checkoutHead`: the head in a scratch worktree, beside the commits
/// of the stack's other layers.
async fn checkout_head(
    root: &str,
    worktrees: &std::path::Path,
    locator: &Value,
    detail: &Value,
    head: &str,
    stack: &Value,
    scratch: &mut Scratch,
) -> Result<Checkout, String> {
    let names = guide_git(
        "PullRequestReviewGuideService.listRemotes",
        root,
        &["remote"],
        None,
    )
    .await?;
    let locator_name = locator["remoteName"].as_str().unwrap_or_default();
    let locator_url = locator["remoteUrl"].as_str().unwrap_or_default();
    let candidates = std::iter::once(locator_name).chain(
        names
            .split('\n')
            .filter(|name| !name.is_empty() && *name != locator_name),
    );
    let matches = |url: Result<String, String>| {
        url.is_ok_and(|url| {
            super::identity::without_credentials(url.split('\n').next().unwrap_or("").trim())
                == locator_url
        })
    };
    let mut remote = None;
    for name in candidates {
        let config_key = format!("remote.{name}.url");
        let get_url = ["remote", "get-url", "--", name];
        let get_config = ["config", "--get-all", config_key.as_str()];
        let operation = "PullRequestReviewGuideService.remoteUrl";
        let (by_name, by_config) = tokio::join!(
            guide_git(operation, root, &get_url, None),
            guide_git(operation, root, &get_config, None),
        );
        if matches(by_name) || matches(by_config) {
            remote = Some(name.to_owned());
            break;
        }
    }
    let Some(remote) = remote else {
        return Err(
            "This project's checkout no longer has a remote for the pull request's repository."
                .to_owned(),
        );
    };
    let base = detail["baseBranch"].as_str().unwrap_or_default();
    guide_git(
        "PullRequestReviewGuideService.checkBaseBranch",
        root,
        &["check-ref-format", "--branch", base],
        None,
    )
    .await?;
    if base.starts_with('+') || base.contains(':') {
        return Err("The pull request's base branch name is not one git can fetch.".to_owned());
    }
    let base_ref = format!("refs/t3/review-guide/{}/base", uuid::Uuid::new_v4());
    scratch.base_ref = Some(base_ref.clone());
    guide_fetch(root, &remote, &format!("+refs/heads/{base}:{base_ref}")).await?;
    let base_tip = crate::vcs::worktree::resolve_commit(root, &base_ref)
        .await
        .map_err(|error| error.detail)?;
    let number = detail["number"].as_u64().unwrap_or_default();
    let provider = detail["provider"].as_str().unwrap_or_default();
    let head_branch = detail["headBranch"].as_str().unwrap_or_default();
    let source = Source {
        root,
        remote: &remote,
        provider,
    };
    let commit = source.head(number, head, head_branch).await?;
    let layers = stack["layers"].as_array().cloned().unwrap_or_default();
    let layers = futures_util::stream::iter(layers)
        .map(|layer| source.layer(layer, number, head))
        .buffered(4)
        .collect()
        .await;
    let failed = |_| "The review guide's scratch checkout could not be made.".to_owned();
    std::fs::create_dir_all(worktrees).map_err(failed)?;
    let directory = tempfile::Builder::new()
        .prefix("review-guide-")
        .tempdir_in(worktrees)
        .map_err(failed)?;
    let path = directory.path().join("checkout").display().to_string();
    scratch.directory = Some(directory);
    guide_git(
        "PullRequestReviewGuideService.addWorktree",
        root,
        &[
            "-c",
            // The checkout is only read: repository hooks (installs, LFS) would slow or fail it.
            "core.hooksPath=/dev/null",
            "worktree",
            "add",
            "--detach",
            "--quiet",
            &path,
            &commit,
        ],
        Some(5 * 60_000),
    )
    .await?;
    scratch.worktree = Some(path.clone());
    let base = guide_git(
        "PullRequestReviewGuideService.mergeBase",
        &path,
        &["merge-base", &base_tip, "HEAD"],
        None,
    )
    .await?
    .trim()
    .to_owned();
    Ok(Checkout { path, base, layers })
}

async fn guide_fetch(root: &str, remote: &str, refspec: &str) -> Result<(), String> {
    guide_git(
        "PullRequestReviewGuideService.fetch",
        root,
        &["fetch", "--quiet", "--no-tags", "--", remote, refspec],
        Some(5 * 60_000),
    )
    .await
    .map(drop)
}

/// `resolveHead`: rev-parse prefers same-named branches and tags over short hashes.
async fn resolve_guide_head(root: &str, sha: &str) -> Result<String, String> {
    let commit = crate::vcs::worktree::resolve_commit(root, sha)
        .await
        .map_err(|error| error.detail)?;
    if commit.starts_with(sha) {
        Ok(commit)
    } else {
        Err(format!(
            "{sha} names {commit} here, a branch or tag rather than the commit."
        ))
    }
}

/// Where a pull request's commits come from.
struct Source<'a> {
    root: &'a str,
    remote: &'a str,
    provider: &'a str,
}

impl Source<'_> {
    async fn layer(&self, layer: Value, number: u64, head: &str) -> text::Layer {
        let own = layer["number"].as_u64().unwrap_or_default();
        let branch = layer["headBranch"].as_str().unwrap_or_default();
        let commit = match layer["headSha"].as_str() {
            _ if own == number => Some(head.to_owned()),
            None => None,
            Some(sha) => match self.head(own, sha, branch).await {
                Ok(commit) => Some(commit),
                Err(detail) => {
                    eprintln!("review guide: head of stack layer #{own} not read: {detail}");
                    None
                }
            },
        };
        text::Layer {
            number: own,
            title: layer["title"].as_str().map(str::to_owned),
            state: layer["state"].as_str().unwrap_or("open").to_owned(),
            head: commit,
        }
    }

    async fn fetched(&self, refspec: &str, sha: &str) -> Result<String, String> {
        guide_fetch(self.root, self.remote, refspec).await?;
        resolve_guide_head(self.root, sha).await
    }

    /// `fetchHead`: the commit the host names, looked for here, then by hash, branch and the
    /// host's own ref.
    async fn head(&self, number: u64, reported: &str, branch: &str) -> Result<String, String> {
        let sha = reported.to_lowercase();
        if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!(
                "The host reported a head for #{number} that is not a commit hash."
            ));
        }
        let mut failures = Vec::new();
        match resolve_guide_head(self.root, &sha).await {
            Ok(commit) => return Ok(commit),
            Err(failure) => failures.push(format!("local objects: {failure}")),
        }
        if sha.len() == 40 || sha.len() == 64 {
            match self.fetched(&sha, &sha).await {
                Ok(commit) => return Ok(commit),
                Err(failure) => failures.push(format!("the commit: {failure}")),
            }
        }
        let branch_ref = format!("refs/heads/{branch}");
        let check = ["check-ref-format", branch_ref.as_str()];
        let operation = "PullRequestReviewGuideService.checkHeadBranch";
        let from_branch = match guide_git(operation, self.root, &check, None).await {
            Ok(_) => self.fetched(&branch_ref, &sha).await,
            Err(failure) => Err(failure),
        };
        match from_branch {
            Ok(commit) => return Ok(commit),
            Err(failure) => failures.push(format!("branch {branch}: {failure}")),
        }
        let head_ref = match self.provider {
            "github" | "forgejo" | "tanstack-source" => format!("refs/pull/{number}/head"),
            "gitlab" => format!("refs/merge-requests/{number}/head"),
            _ => String::new(),
        };
        if !head_ref.is_empty() {
            match self.fetched(&head_ref, &sha).await {
                Ok(commit) => return Ok(commit),
                Err(failure) => failures.push(format!("{head_ref}: {failure}")),
            }
        }
        Err(format!(
            "Could not find head {sha} of #{number}. {}",
            failures.join(" ")
        ))
    }
}
