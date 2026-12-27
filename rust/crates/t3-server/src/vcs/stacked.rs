//! `git.runStackedAction` (`GitManager.runStackedAction`): an optional feature branch, a commit,
//! a push and a pull request, reported as progress events. Commit messages, branch names and
//! pull request content come from the source control writer model when none is given.

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};
use tokio::sync::{mpsc, oneshot};

use super::commit::{self, CommitEvent, CommitOptions, CommitOutcome, Stage};
use super::driver::{self, GitCommandError, Opts, trim_ascii};
use super::status;
use super::writer::{self, Suggestion, WriterSettings};
use crate::SharedState;

/// `COMMIT_TIMEOUT_MS`: a hung commit hook fails the step instead of holding it forever.
const COMMIT_TIMEOUT_MS: u64 = 10 * 60_000;
/// `TOAST_DESCRIPTION_MAX`.
const TOAST_DESCRIPTION_MAX: usize = 72;
/// `MAX_PROGRESS_TEXT_LENGTH`.
const MAX_PROGRESS_TEXT_LENGTH: usize = 500;
const COMMIT_INDEX_SYNC_FAILED_DESCRIPTION: &str =
    "Git could not update its index after the commit. Check git status before your next commit.";

/// JavaScript `\s`.
pub fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// `parseCustomCommitMessage`: drops blank lines around the body but keeps its first line's
/// indentation (indented code).
fn parse_custom_commit_message(raw: &str) -> Option<(String, String)> {
    let normalized = raw.replace("\r\n", "\n");
    let normalized = normalized.trim_matches(js_space);
    let (first, mut body) = normalized.split_once('\n').unwrap_or((normalized, ""));
    let subject = first.trim_matches(js_space);
    if subject.is_empty() {
        return None;
    }
    while let Some(rest) = body.trim_start_matches([' ', '\t']).strip_prefix('\n') {
        body = rest;
    }
    Some((
        subject.to_owned(),
        body.trim_end_matches(js_space).to_owned(),
    ))
}

/// A failed step: the error on the wire and its `message`.
pub struct Failure {
    pub wire: Value,
    pub message: String,
}

impl From<GitCommandError> for Failure {
    fn from(error: GitCommandError) -> Self {
        Self {
            message: error.message(),
            wire: error.to_wire(),
        }
    }
}

impl From<Box<GitCommandError>> for Failure {
    fn from(error: Box<GitCommandError>) -> Self {
        (*error).into()
    }
}

/// `GitManagerError`.
pub fn manager(operation: &str, cwd: &str, reason: Option<&str>, detail: &str) -> Failure {
    let mut wire = json!({"_tag": "GitManagerError", "operation": operation, "cwd": cwd});
    if let Some(reason) = reason {
        wire["reason"] = json!(reason);
    }
    wire["detail"] = json!(detail);
    Failure {
        wire,
        message: format!("Git manager failed in {operation}: {detail}"),
    }
}

fn text_failure((wire, message): (Value, String)) -> Failure {
    Failure { wire, message }
}

/// Progress events, each sent as it happens.
pub struct Progress {
    tx: mpsc::Sender<Vec<Value>>,
    base: Value,
}

impl Progress {
    /// Progress nobody follows, for an opening that reports only its result.
    pub fn silent() -> Self {
        let (tx, _) = mpsc::channel(1);
        Self {
            tx,
            base: json!({}),
        }
    }

    pub async fn emit(&self, kind: &str, extra: Value) {
        let mut event = self.base.clone();
        event["kind"] = json!(kind);
        if let (Some(target), Some(source)) = (event.as_object_mut(), extra.as_object()) {
            for (k, v) in source {
                target.insert(k.clone(), v.clone());
            }
        }
        let _ = self.tx.send(vec![event]).await;
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// `truncateText`: at most 72 UTF-16 units, cut at a grapheme boundary.
fn truncate_text(value: &str) -> String {
    if value.encode_utf16().count() <= TOAST_DESCRIPTION_MAX {
        return value.to_owned();
    }
    format!(
        "{}...",
        writer::slice_whole_graphemes(value, TOAST_DESCRIPTION_MAX - 3).trim_end_matches(js_space)
    )
}

fn with_description(title: String, description: Option<&str>) -> Value {
    match description.filter(|d| !d.is_empty()) {
        Some(description) => json!({"title": title, "description": truncate_text(description)}),
        None => json!({"title": title}),
    }
}

/// `sanitizeProgressText`: hook output without colours, trimmed, at most 500 units.
fn sanitize_progress_text(text: &str) -> Option<String> {
    let re = regex::Regex::new(
        r"[\x1b\x{9b}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d/#&.:=?%@~_]*)*)?\x07)|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-ntqry=><~]))",
    )
    .expect("valid");
    let stripped = re.replace_all(text, "");
    let trimmed = stripped.trim_matches(js_space);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.encode_utf16().count() <= MAX_PROGRESS_TEXT_LENGTH {
        return Some(trimmed.to_owned());
    }
    Some(
        writer::slice_whole_graphemes(trimmed, MAX_PROGRESS_TEXT_LENGTH)
            .trim_end_matches(js_space)
            .to_owned(),
    )
}

/// `statusDetails`: the checkout's branch and its upstream, after a stale upstream is fetched.
pub struct Details {
    pub branch: Option<String>,
    pub upstream_ref: Option<String>,
    pub has_upstream: bool,
    pub ahead: u64,
    pub behind: u64,
    pub is_default: bool,
}

pub async fn status_details(cwd: &str, refresh: bool) -> Result<Details, GitCommandError> {
    if refresh {
        let _ = status::refresh_upstream_if_stale(cwd, None).await;
    }
    let local = status::local_status(cwd, false).await?;
    let remote = status::remote_status(cwd, false)
        .await?
        .unwrap_or(Value::Null);
    let branch = local["refName"].as_str().map(str::to_owned);
    let upstream_ref = match &branch {
        Some(name) => super::push::read_current_upstream_ref(cwd, Some(name)).await,
        None => None,
    };
    Ok(Details {
        has_upstream: upstream_ref.is_some(),
        upstream_ref,
        ahead: remote["aheadCount"].as_u64().unwrap_or(0),
        behind: remote["behindCount"].as_u64().unwrap_or(0),
        is_default: local["isDefaultRef"] == true,
        branch,
    })
}

/// `resolveCommitAndBranchSuggestion`: the user's message, else one generated from the staged
/// changes. `None` when nothing would be committed.
async fn suggestion(
    state: &SharedState,
    settings: &WriterSettings,
    cwd: &str,
    branch: Option<&str>,
    commit_message: Option<&str>,
    include_branch: bool,
    file_paths: Option<&[String]>,
) -> Result<Option<Suggestion>, Failure> {
    let custom = parse_custom_commit_message(commit_message.unwrap_or_default());
    let Some((summary, patch)) =
        commit::prepare_commit_context(cwd, file_paths, custom.is_none()).await?
    else {
        return Ok(None);
    };
    if let Some((subject, body)) = custom {
        let branch = include_branch.then(|| writer::sanitize_feature_branch_name(&subject));
        return Ok(Some(Suggestion {
            subject,
            body,
            branch,
        }));
    }
    writer::generate_commit_message(
        state,
        settings,
        cwd,
        branch,
        &summary,
        &patch,
        include_branch,
    )
    .await
    .map(Some)
    .map_err(text_failure)
}

/// What the action knows while it runs, for `action_failed`.
#[derive(Default)]
struct Run {
    phase: Option<&'static str>,
    created_branch: Option<String>,
}

/// `runFeatureBranchStep`: a new branch named for the change, checked out before the commit.
async fn feature_branch_step(
    state: &SharedState,
    settings: &WriterSettings,
    cwd: &str,
    branch: Option<&str>,
    commit_message: Option<&str>,
    file_paths: Option<&[String]>,
    run: &mut Run,
) -> Result<(String, Suggestion), Failure> {
    let start_point = |checked_out: Option<String>| async move {
        match checked_out {
            Some(branch) => Some(format!("refs/heads/{branch}")),
            None => driver::exec(
                "GitVcsDriver.resolveCommit",
                cwd,
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
                Opts::lenient(),
            )
            .await
            .ok()
            .filter(|r| r.exit_code == 0)
            .map(|r| trim_ascii(&r.stdout).to_owned()),
        }
    };
    let start = start_point(branch.map(str::to_owned)).await;
    let Some(suggestion) = suggestion(
        state,
        settings,
        cwd,
        branch,
        commit_message,
        true,
        file_paths,
    )
    .await?
    else {
        return Err(manager(
            "runFeatureBranchStep",
            cwd,
            None,
            "Cannot create a feature branch because there are no changes to commit.",
        ));
    };
    let preferred = suggestion
        .branch
        .clone()
        .unwrap_or_else(|| writer::sanitize_feature_branch_name(&suggestion.subject));
    let existing: Vec<String> = driver::exec(
        "GitVcsDriver.listLocalBranchNames",
        cwd,
        &["branch", "--list", "--format=%(refname:short)"],
        Opts::default(),
    )
    .await?
    .stdout
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .map(str::to_owned)
    .collect();
    let resolved = writer::resolve_auto_feature_branch_name(&existing, Some(&preferred));
    // Asked once the branch name is ready: preparing it can take a while.
    crate::forge::pr_thread::assert_checkout_idle(
        state,
        "GitWorkflowService.runStackedAction",
        cwd,
    )
    .await?;
    // Another checkout can switch HEAD while the branch name is generated.
    let checked_out = driver::current_branch(cwd).await?;
    if checked_out.as_deref() != branch || start_point(checked_out).await != start {
        return Err(manager(
            "runFeatureBranchStep",
            cwd,
            None,
            &format!(
                "{} is no longer checked out at {cwd}. Nothing was changed.",
                branch.unwrap_or("The starting commit")
            ),
        ));
    }
    super::refs::create_ref(cwd, &resolved, false).await?;
    match super::refs::switch_ref(cwd, &resolved).await {
        Ok(_) => run.created_branch = Some(resolved.clone()),
        Err(error) => {
            // A failing post-checkout hook can leave HEAD on the new branch.
            if driver::current_branch(cwd).await.ok().flatten().as_deref() == Some(&resolved) {
                run.created_branch = Some(resolved.clone());
            }
            return Err(error.into());
        }
    }
    Ok((resolved, suggestion))
}

/// `runCommitStep`.
#[allow(clippy::too_many_arguments)]
async fn commit_step(
    state: &SharedState,
    settings: &WriterSettings,
    progress: &Progress,
    cwd: &str,
    branch: Option<&str>,
    commit_message: Option<&str>,
    pre_resolved: Option<Suggestion>,
    file_paths: Option<&[String]>,
    expected_branch: Option<&str>,
) -> Result<(Value, bool), Failure> {
    let custom = parse_custom_commit_message(commit_message.unwrap_or_default());
    let was_pre_resolved = pre_resolved.is_some();
    let mut chosen = pre_resolved.or_else(|| {
        custom.clone().map(|(subject, body)| Suggestion {
            subject,
            body,
            branch: None,
        })
    });
    if chosen.is_none() {
        if commit_message.is_none_or(|m| m.trim_matches(js_space).is_empty()) {
            progress
                .emit(
                    "phase_started",
                    json!({"phase": "commit", "label": "Generating commit message..."}),
                )
                .await;
        }
        chosen = suggestion(
            state,
            settings,
            cwd,
            branch,
            commit_message,
            false,
            file_paths,
        )
        .await?;
    }
    let Some(chosen) = chosen else {
        return Ok((json!({"status": "skipped_no_changes"}), false));
    };
    progress
        .emit(
            "phase_started",
            json!({"phase": "commit", "label": "Committing..."}),
        )
        .await;
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let committing = async move {
        let outcome = commit::commit(
            cwd,
            &chosen.subject,
            &chosen.body,
            CommitOptions {
                timeout_ms: COMMIT_TIMEOUT_MS,
                expected_branch,
                stage: Some(Stage {
                    file_paths,
                    unverified: !was_pre_resolved && custom.is_some(),
                }),
                progress: Some(&events_tx),
            },
        )
        .await;
        drop(events_tx);
        (outcome, chosen.subject)
    };
    let mut current_hook: Option<String> = None;
    let forwarding = async {
        while let Some(event) = events.recv().await {
            match event {
                CommitEvent::HookStarted(name) => {
                    current_hook = Some(name.clone());
                    progress
                        .emit("hook_started", json!({"hookName": name}))
                        .await;
                }
                CommitEvent::HookFinished {
                    name,
                    exit_code,
                    duration_ms,
                } => {
                    if current_hook.as_deref() == Some(&name) {
                        current_hook = None;
                    }
                    progress
                        .emit(
                            "hook_finished",
                            json!({"hookName": name, "exitCode": exit_code, "durationMs": duration_ms}),
                        )
                        .await;
                }
                CommitEvent::Output { stream, text } => {
                    if let Some(text) = sanitize_progress_text(&text) {
                        progress
                            .emit(
                                "hook_output",
                                json!({"hookName": current_hook, "stream": stream, "text": text}),
                            )
                            .await;
                    }
                }
            }
        }
    };
    let ((outcome, subject), ()) = tokio::join!(committing, forwarding);
    match outcome? {
        CommitOutcome::NothingToCommit => Ok((json!({"status": "skipped_no_changes"}), false)),
        CommitOutcome::Created {
            commit_sha,
            index_sync_failed,
        } => {
            if let Some(name) = current_hook {
                progress
                    .emit(
                        "hook_finished",
                        json!({"hookName": name, "exitCode": 0, "durationMs": null}),
                    )
                    .await;
            }
            Ok((
                json!({"status": "created", "commitSha": commit_sha, "subject": subject}),
                index_sync_failed,
            ))
        }
    }
}

/// `changeRequestTermsFor`: the host's words for a change request.
async fn change_request_terms(cwd: &str) -> super::pr_step::Terms {
    let kind = crate::forge::kinds::detect_provider_context(cwd)
        .await
        .map_or("unknown", |context| context.provider.kind);
    super::pr_step::terms_for(kind)
}

/// `summarizeGitActionResult` + `buildCompletionToast`.
async fn completion_toast(
    cwd: &str,
    action: &str,
    branch_step: &Value,
    commit: &Value,
    push: &Value,
    pr: &Value,
) -> Value {
    let terms = change_request_terms(cwd).await;
    let mut toast = if pr["status"] == "created" || pr["status"] == "opened_existing" {
        let number = pr["number"]
            .as_u64()
            .map(|n| format!(" #{n}"))
            .unwrap_or_default();
        let verb = if pr["status"] == "created" {
            "Created"
        } else {
            "Opened"
        };
        with_description(
            format!("{verb} {}{number}", terms.short_label),
            pr["title"].as_str(),
        )
    } else if push["status"] == "pushed" {
        let sha = commit["commitSha"]
            .as_str()
            .map(|s| format!(" {}", short_sha(s)))
            .unwrap_or_default();
        let target = push["upstreamBranch"]
            .as_str()
            .or(push["branch"].as_str())
            .map(|b| format!(" to {b}"))
            .unwrap_or_default();
        with_description(format!("Pushed{sha}{target}"), commit["subject"].as_str())
    } else if commit["status"] == "created" {
        let title = commit["commitSha"].as_str().map_or_else(
            || "Committed changes".to_owned(),
            |s| format!("Committed {}", short_sha(s)),
        );
        with_description(title, commit["subject"].as_str())
    } else {
        json!({"title": "Done"})
    };
    let final_status = if action == "commit" {
        None
    } else {
        status_details(cwd, false).await.ok()
    };
    let final_branch = final_status
        .as_ref()
        .and_then(|details| details.branch.as_ref());
    let current_is_default = final_branch.is_some()
        && final_status
            .as_ref()
            .is_some_and(|details| details.is_default);
    let explicit_pr = ((pr["status"] == "created" || pr["status"] == "opened_existing")
        && pr["url"].is_string())
    .then(|| pr["url"].clone());
    let open_pr = explicit_pr;
    let is_push_action = matches!(
        action,
        "push" | "create_pr" | "commit_push" | "commit_push_pr"
    );
    let cta = if action == "commit" && commit["status"] == "created" {
        json!({"kind": "run_action", "label": "Push", "action": {"kind": "push"}})
    } else if is_push_action
        && open_pr.is_some()
        && (!current_is_default || pr["status"] == "created" || pr["status"] == "opened_existing")
    {
        json!({"kind": "open_pr", "label": format!("View {}", terms.short_label), "url": open_pr})
    } else if matches!(action, "push" | "commit_push")
        && push["status"] == "pushed"
        && final_status.is_some()
        && !current_is_default
    {
        json!({"kind": "run_action", "label": format!("Create {}", terms.short_label), "action": {"kind": "create_pr"}})
    } else {
        json!({"kind": "none"})
    };
    let _ = branch_step;
    toast["cta"] = cta;
    toast
}

async fn run(
    state: &SharedState,
    input: &Value,
    progress: &Progress,
    run: &mut Run,
) -> Result<Value, Failure> {
    let cwd = input["cwd"].as_str().unwrap_or_default();
    let action = input["action"].as_str().unwrap_or_default();
    let commit_message = input["commitMessage"].as_str();
    let expected_branch = input["expectedBranch"].as_str();
    let file_paths: Option<Vec<String>> = input["filePaths"].as_array().map(|paths| {
        paths
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    });
    let initial = status_details(cwd, true).await?;
    let wants_commit = matches!(action, "commit" | "commit_push" | "commit_push_pr");
    let wants_pr = matches!(action, "create_pr" | "commit_push_pr");
    let wants_push = matches!(action, "push" | "commit_push" | "commit_push_pr")
        || (action == "create_pr"
            && (!initial.has_upstream || super::pr_step::create_needs_push(cwd, &initial).await));
    let feature_branch = input["featureBranch"].as_bool() == Some(true);
    if feature_branch && !wants_commit {
        return Err(manager(
            "runStackedAction",
            cwd,
            None,
            "Feature-branch checkout is only supported for commit actions.",
        ));
    }
    let mut phases = Vec::new();
    if feature_branch {
        phases.push("branch");
    }
    if wants_commit {
        phases.push("commit");
    }
    if wants_push {
        phases.push("push");
    }
    if wants_pr {
        phases.push("pr");
    }
    progress
        .emit("action_started", json!({"phases": phases}))
        .await;
    if !feature_branch && wants_push && initial.branch.is_none() {
        return Err(manager(
            "runStackedAction",
            cwd,
            None,
            "Cannot push from detached HEAD.",
        ));
    }
    if !feature_branch && wants_pr && initial.branch.is_none() {
        return Err(manager(
            "runStackedAction",
            cwd,
            None,
            "Cannot create a pull request from detached HEAD.",
        ));
    }
    if let Some(expected) = expected_branch
        && initial.branch.as_deref() != Some(expected)
    {
        return Err(manager(
            "runStackedAction",
            cwd,
            None,
            &format!("{expected} is no longer checked out at {cwd}. Nothing was changed."),
        ));
    }
    // A feature branch moves the checkout on purpose; otherwise later steps keep the same branch.
    let step_branch = if feature_branch {
        None
    } else {
        expected_branch
    };
    let settings = writer::writer_settings(state, input).await;
    let mut branch_step = json!({"status": "skipped_not_requested"});
    let mut pre_resolved = None;
    if feature_branch {
        run.phase = Some("branch");
        progress
            .emit(
                "phase_started",
                json!({"phase": "branch", "label": "Preparing feature branch..."}),
            )
            .await;
        let (name, suggestion) = feature_branch_step(
            state,
            &settings,
            cwd,
            initial.branch.as_deref(),
            commit_message,
            file_paths.as_deref(),
            run,
        )
        .await?;
        branch_step = json!({"status": "created", "name": name});
        pre_resolved = Some(suggestion);
    }
    let current_branch = branch_step["name"]
        .as_str()
        .map(str::to_owned)
        .or(initial.branch.clone());
    let terms = if wants_pr {
        Some(change_request_terms(cwd).await)
    } else {
        None
    };
    // A stale or missing origin/HEAD hides the default branch from status, so check here
    // before anything is committed or pushed to it.
    if wants_pr
        && !feature_branch
        && let Some(branch) = &initial.branch
    {
        super::pr_step::ensure_head_is_not_base(state, cwd, &initial, branch).await?;
    }
    let mut index_sync_failed = false;
    let commit = if wants_commit {
        run.phase = Some("commit");
        let (commit, failed) = commit_step(
            state,
            &settings,
            progress,
            cwd,
            current_branch.as_deref(),
            commit_message,
            pre_resolved,
            file_paths.as_deref(),
            step_branch,
        )
        .await?;
        index_sync_failed = failed;
        commit
    } else {
        json!({"status": "skipped_not_requested"})
    };
    let push_step = if wants_push {
        progress
            .emit(
                "phase_started",
                json!({"phase": "push", "label": "Pushing..."}),
            )
            .await;
        run.phase = Some("push");
        let named = step_branch.or(if wants_pr {
            current_branch.as_deref()
        } else {
            None
        });
        let pushed =
            super::push::push_current_branch(cwd, current_branch.as_deref(), named, None).await?;
        if pushed["status"] == "pushed"
            && let Some(branch) = pushed["branch"].as_str()
        {
            super::pr_step::share_branch_base(state, cwd, branch).await;
        }
        pushed
    } else {
        json!({"status": "skipped_not_requested"})
    };
    let pr = if let Some(terms) = terms {
        progress
            .emit(
                "phase_started",
                json!({"phase": "pr", "label": format!("Preparing {}...", terms.short_label)}),
            )
            .await;
        run.phase = Some("pr");
        let push_remote = match (
            push_step["pushRemote"].as_str(),
            push_step["upstreamBranch"].as_str(),
        ) {
            (Some(remote), Some(upstream)) if !remote.is_empty() && !upstream.is_empty() => {
                Some((remote.to_owned(), upstream.to_owned()))
            }
            _ => None,
        };
        // The push sent this branch, so the request must not follow a later checkout.
        super::pr_step::run(
            state,
            &settings,
            progress,
            cwd,
            current_branch.as_deref(),
            push_remote,
            current_branch.as_deref(),
        )
        .await?
    } else {
        json!({"status": "skipped_not_requested"})
    };
    let mut toast = completion_toast(cwd, action, &branch_step, &commit, &push_step, &pr).await;
    if index_sync_failed {
        toast["description"] = json!(COMMIT_INDEX_SYNC_FAILED_DESCRIPTION);
    }
    let result = json!({"action": action, "branch": branch_step, "commit": commit, "push": push_step, "pr": pr, "toast": toast});
    progress
        .emit("action_finished", json!({"result": result}))
        .await;
    Ok(result)
}

/// `linkCreatedPullRequest`: the pull request the action opened belongs to the thread it ran for.
/// The action already succeeded, so a link that cannot be made is dropped.
async fn link_created_pull_request(state: &SharedState, thread_id: &str, pr: &Value) {
    let Some(url) = pr["url"].as_str().filter(|_| {
        matches!(pr["status"].as_str(), Some("created" | "opened_existing"))
            && pr["number"].is_u64()
    }) else {
        return;
    };
    let Some(link) = crate::mcp::tools::pull_requests::parse_change_request_url(url) else {
        return;
    };
    let command = json!({
        "type": "thread.pull-request.link",
        "commandId": format!("server:pr-created-link:{}", uuid::Uuid::new_v4()),
        "threadId": thread_id,
        "host": link.host,
        "repository": link.repository,
        "number": link.number,
        "url": url,
        "source": "created",
    });
    if state
        .orchestrator
        .dispatch_server_json(command)
        .await
        .is_err()
    {
        eprintln!("vcs: failed to link the created pull request to thread {thread_id}");
    }
}

/// Starts the action; its events arrive on the feed, then its exit.
pub fn start(
    state: SharedState,
    input: Value,
) -> (mpsc::Receiver<Vec<Value>>, oneshot::Receiver<Exit>) {
    let (tx, rx) = mpsc::channel(64);
    let (exit_tx, exit_rx) = oneshot::channel();
    tokio::spawn(async move {
        let cwd = input["cwd"].as_str().unwrap_or_default().to_owned();
        let broadcaster = super::broadcaster::get();
        // `ensureGit`: a folder that is no repository fails before any progress.
        if driver::repository_root(&cwd).await.is_none() {
            let error = crate::forge::git_pull_requests::unresolved_driver(
                "GitWorkflowService.runStackedAction",
                &cwd,
            );
            drop(tx);
            let _ = exit_tx.send(Exit::Failure {
                cause: vec![CauseReason::Fail { error }],
            });
            return;
        }
        let progress = Progress {
            tx,
            base: json!({"actionId": input["actionId"], "cwd": cwd, "action": input["action"]}),
        };
        let mut state_run = Run::default();
        let outcome = run(&state, &input, &progress, &mut state_run).await;
        let exit = match outcome {
            Ok(result) => {
                if let Some(thread_id) = input["threadId"].as_str() {
                    link_created_pull_request(&state, thread_id, &result["pr"]).await;
                }
                if result["push"]["status"] == "pushed" {
                    crate::forge::pull_requests::refresh_project_state(true);
                }
                Exit::Success { value: Value::Null }
            }
            Err(error) => {
                let mut extra = json!({"phase": state_run.phase, "message": error.message});
                if let Some(branch) = &state_run.created_branch {
                    extra["createdBranch"] = json!(branch);
                }
                progress.emit("action_failed", extra).await;
                Exit::Failure {
                    cause: vec![CauseReason::Fail { error: error.wire }],
                }
            }
        };
        broadcaster.refresh_in_background(&cwd);
        drop(progress);
        let _ = exit_tx.send(exit);
    });
    (rx, exit_rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_commit_messages_keep_an_indented_body() {
        assert_eq!(
            parse_custom_commit_message(" Fix it \r\n\r\n  \n    let x = 1;\r\n\n"),
            Some(("Fix it".into(), "    let x = 1;".into()))
        );
        assert_eq!(parse_custom_commit_message(" \n "), None);
    }

    #[test]
    fn progress_text_drops_colours() {
        assert_eq!(
            sanitize_progress_text("  \u{1b}[31merror\u{1b}[0m  "),
            Some("error".into())
        );
        assert_eq!(sanitize_progress_text(" \t "), None);
    }
}
