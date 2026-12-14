//! `git.runStackedAction` (`GitManager.runStackedAction`): commit, push, or both, reported as
//! progress events. Writing a commit message or branch name needs a text-generation provider and
//! opening a pull request needs the source control provider; those steps fail with a
//! `GitManagerError` that says so.

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};
use tokio::sync::{mpsc, oneshot};

use super::driver::{self, GitCommandError, Opts, js_len, trim_ascii};
use super::status;

/// `COMMIT_TIMEOUT_MS`: a hung commit hook fails the step instead of holding it forever.
const COMMIT_TIMEOUT_MS: u64 = 10 * 60_000;

/// `parseCustomCommitMessage`: drops blank lines around the body but keeps its first line's
/// indentation (indented code).
fn parse_custom_commit_message(raw: &str) -> Option<(String, String)> {
    let js_space = |c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}';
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

enum StepError {
    Git(Box<GitCommandError>),
    Manager(String),
}

impl StepError {
    fn message(&self) -> String {
        match self {
            Self::Git(error) => error.message(),
            Self::Manager(detail) => format!("Git manager failed in runStackedAction: {detail}"),
        }
    }

    fn to_wire(&self, cwd: &str) -> Value {
        match self {
            Self::Git(error) => error.to_wire(),
            Self::Manager(detail) => {
                json!({"_tag": "GitManagerError", "operation": "runStackedAction", "cwd": cwd, "detail": detail})
            }
        }
    }
}

struct Progress<'a> {
    tx: &'a mpsc::Sender<Vec<Value>>,
    base: Value,
    pending: Vec<Value>,
}

impl Progress<'_> {
    fn event(&self, kind: &str, extra: Value) -> Value {
        let mut event = self.base.clone();
        event["kind"] = json!(kind);
        if let (Some(target), Some(source)) = (event.as_object_mut(), extra.as_object()) {
            for (k, v) in source {
                target.insert(k.clone(), v.clone());
            }
        }
        event
    }

    fn queue(&mut self, kind: &str, extra: Value) {
        let event = self.event(kind, extra);
        self.pending.push(event);
    }

    async fn flush(&mut self) {
        if !self.pending.is_empty() {
            let _ = self.tx.send(std::mem::take(&mut self.pending)).await;
        }
    }
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn with_description(title: String, description: Option<&str>) -> Value {
    match description.filter(|d| !d.is_empty()) {
        Some(description) => {
            let units: Vec<u16> = description.encode_utf16().collect();
            let text = if units.len() <= 160 {
                description.to_owned()
            } else {
                format!("{}...", String::from_utf16_lossy(&units[..157]).trim_end())
            };
            json!({"title": title, "description": text})
        }
        None => json!({"title": title}),
    }
}

fn strip_vt(text: &str) -> String {
    let re =
        regex::Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*(\x07|\x1b\\)").expect("valid");
    re.replace_all(text, "").into_owned()
}

/// `pushCurrentBranch` for the common cases: up to date, first push (sets the upstream), push.
async fn push(cwd: &str, expected: Option<&str>) -> Result<Value, StepError> {
    let _ = status::refresh_upstream_if_stale(cwd, None).await;
    let branch = driver::current_branch(cwd)
        .await
        .map_err(|e| StepError::Git(Box::new(e)))?;
    let base = |detail: &str| GitCommandError {
        argument_count: Some(1),
        ..GitCommandError::new("GitVcsDriver.pushCurrentBranch", "git", cwd, detail)
    };
    if let Some(expected) = expected
        && branch.as_deref() != Some(expected)
    {
        return Err(StepError::Git(Box::new(base(&format!(
            "{expected} is no longer checked out at {cwd}. Nothing was pushed."
        )))));
    }
    let Some(branch) = branch else {
        return Err(StepError::Git(Box::new(base(
            "Cannot push from detached HEAD.",
        ))));
    };
    let remote = status::remote_status(cwd, false)
        .await
        .map_err(|e| StepError::Git(Box::new(e)))?
        .unwrap_or(Value::Null);
    let has_upstream = remote["hasUpstream"].as_bool() == Some(true);
    let upstream = driver::exec(
        "GitVcsDriver.readCurrentUpstreamRef",
        cwd,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
        Opts::lenient(),
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| trim_ascii(&r.stdout).to_owned());
    if has_upstream && remote["aheadCount"] == 0 && remote["behindCount"] == 0 {
        let mut result = json!({"status": "skipped_up_to_date", "branch": branch});
        if let Some(upstream) = upstream {
            result["upstreamBranch"] = json!(upstream);
        }
        return Ok(result);
    }
    let source = format!("refs/heads/{branch}");
    if has_upstream {
        driver::exec(
            "GitVcsDriver.pushCurrentBranch.push",
            cwd,
            &["push"],
            Opts {
                timeout_ms: Some(u64::MAX / 4),
                env: vec![("LANGUAGE".into(), "C".into())],
                ..Opts::default()
            },
        )
        .await
        .map_err(|e| StepError::Git(Box::new(e)))?;
        return Ok(
            json!({"status": "pushed", "branch": branch, "upstreamBranch": upstream, "setUpstream": false}),
        );
    }
    let Some(remote_name) = driver::find_primary_remote_name(cwd).await else {
        return Err(StepError::Git(Box::new(base(
            "Cannot push because no git remote is configured for this repository.",
        ))));
    };
    let refspec = format!("{source}:refs/heads/{branch}");
    driver::exec(
        "GitVcsDriver.pushCurrentBranch.pushWithUpstream",
        cwd,
        &["push", "--set-upstream", "--", &remote_name, &refspec],
        Opts {
            timeout_ms: Some(u64::MAX / 4),
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::default()
        },
    )
    .await
    .map_err(|e| StepError::Git(Box::new(e)))?;
    Ok(
        json!({"status": "pushed", "branch": branch, "upstreamBranch": format!("{remote_name}/{branch}"), "setUpstream": true}),
    )
}

async fn run(
    input: &Value,
    progress: &mut Progress<'_>,
    phase: &mut Option<&'static str>,
) -> Result<Value, StepError> {
    let cwd = input["cwd"].as_str().unwrap_or_default();
    let action = input["action"].as_str().unwrap_or_default();
    let local = status::local_status(cwd, false)
        .await
        .map_err(|e| StepError::Git(Box::new(e)))?;
    let branch = local["refName"].as_str().map(str::to_owned);
    let wants_commit = matches!(action, "commit" | "commit_push" | "commit_push_pr");
    let wants_pr = matches!(action, "create_pr" | "commit_push_pr");
    let remote = status::remote_status(cwd, false)
        .await
        .map_err(|e| StepError::Git(Box::new(e)))?
        .unwrap_or(Value::Null);
    let wants_push = matches!(action, "push" | "commit_push" | "commit_push_pr")
        || (action == "create_pr" && remote["hasUpstream"] != true);
    let feature_branch = input["featureBranch"].as_bool() == Some(true);
    if feature_branch && !wants_commit {
        return Err(StepError::Manager(
            "Feature-branch checkout is only supported for commit actions.".into(),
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
    progress.queue("action_started", json!({"phases": phases}));
    if !feature_branch && wants_push && branch.is_none() {
        return Err(StepError::Manager("Cannot push from detached HEAD.".into()));
    }
    if !feature_branch && wants_pr && branch.is_none() {
        return Err(StepError::Manager(
            "Cannot create a pull request from detached HEAD.".into(),
        ));
    }
    if let Some(expected) = input["expectedBranch"].as_str()
        && branch.as_deref() != Some(expected)
    {
        return Err(StepError::Manager(format!(
            "{expected} is no longer checked out at {cwd}. Nothing was changed."
        )));
    }
    if feature_branch {
        return Err(StepError::Manager("Naming a feature branch needs a text generation provider, which this server does not run yet.".into()));
    }
    let branch_step = json!({"status": "skipped_not_requested"});
    let mut commit = json!({"status": "skipped_not_requested"});
    if wants_commit {
        progress.queue(
            "phase_started",
            json!({"phase": "commit", "label": "Committing..."}),
        );
        progress.flush().await;
        *phase = Some("commit");
        let Some((subject, body)) = input["commitMessage"]
            .as_str()
            .and_then(parse_custom_commit_message)
        else {
            return Err(StepError::Manager("Writing a commit message needs a text generation provider, which this server does not run yet.".into()));
        };
        let files: Vec<String> = input["filePaths"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if files.is_empty() {
            driver::exec(
                "GitVcsDriver.commit.addAll",
                cwd,
                &["add", "-A"],
                Opts::default(),
            )
            .await
            .map_err(|e| StepError::Git(Box::new(e)))?;
        } else {
            let mut args = vec!["add", "-A", "--"];
            args.extend(files.iter().map(String::as_str));
            driver::exec(
                "GitVcsDriver.commit.addSelected",
                cwd,
                &args,
                Opts::default(),
            )
            .await
            .map_err(|e| StepError::Git(Box::new(e)))?;
        }
        let staged = driver::exec(
            "GitVcsDriver.commit.hasStaged",
            cwd,
            &["diff", "--cached", "--quiet"],
            Opts::lenient(),
        )
        .await
        .map_err(|e| StepError::Git(Box::new(e)))?;
        if staged.exit_code == 0 {
            commit = json!({"status": "skipped_no_changes"});
        } else {
            let mut args: Vec<&str> = Vec::new();
            if !files.is_empty() {
                args.extend(["-c", "core.abbrev=no"]);
            }
            args.extend(["commit", "-m", &subject]);
            if !body.is_empty() {
                args.extend(["-m", &body]);
            }
            if !files.is_empty() {
                args.push("--only");
                args.push("--");
                args.extend(files.iter().map(String::as_str));
            }
            let result = driver::exec(
                "GitVcsDriver.commit",
                cwd,
                &args,
                Opts {
                    timeout_ms: Some(COMMIT_TIMEOUT_MS),
                    ..Opts::lenient()
                },
            )
            .await
            .map_err(|e| StepError::Git(Box::new(e)))?;
            for line in result.stdout.lines() {
                let text = strip_vt(line);
                let text = text.trim();
                if !text.is_empty() {
                    progress.queue(
                        "hook_output",
                        json!({"hookName": null, "stream": "stdout", "text": text}),
                    );
                }
            }
            progress.flush().await;
            if result.exit_code != 0 {
                return Err(StepError::Git(Box::new(GitCommandError {
                    argument_count: Some(3),
                    exit_code: Some(result.exit_code),
                    stdout_length: Some(js_len(&result.stdout)),
                    stderr_length: Some(js_len(&result.stderr)),
                    reason: driver::classify_git_failure(&result.stderr),
                    ..GitCommandError::new(
                        "GitVcsDriver.commit",
                        "git",
                        cwd,
                        "Git command exited with a non-zero status.",
                    )
                })));
            }
            let sha = driver::stdout(
                "GitVcsDriver.commit.head",
                cwd,
                &["rev-parse", "HEAD"],
                false,
            )
            .await
            .map_err(|e| StepError::Git(Box::new(e)))?
            .trim()
            .to_owned();
            commit = json!({"status": "created", "commitSha": sha, "subject": subject});
        }
    }
    let mut push_step = json!({"status": "skipped_not_requested"});
    if wants_push {
        progress.queue(
            "phase_started",
            json!({"phase": "push", "label": "Pushing..."}),
        );
        progress.flush().await;
        *phase = Some("push");
        push_step = push(cwd, input["expectedBranch"].as_str()).await?;
    }
    if wants_pr {
        progress.queue(
            "phase_started",
            json!({"phase": "pr", "label": "Preparing PR..."}),
        );
        progress.flush().await;
        *phase = Some("pr");
        return Err(StepError::Manager("Opening a pull request needs the source control provider, which this server does not run yet.".into()));
    }
    let pr = json!({"status": "skipped_not_requested"});
    let title = if push_step["status"] == "pushed" {
        let sha = commit["commitSha"]
            .as_str()
            .map(short_sha)
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        let target = push_step["upstreamBranch"]
            .as_str()
            .or(push_step["branch"].as_str())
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
    let is_default = if action == "commit" {
        false
    } else {
        status::remote_status(cwd, false)
            .await
            .ok()
            .flatten()
            .is_some()
            && local["isDefaultRef"] == true
    };
    let cta = if action == "commit" && commit["status"] == "created" {
        json!({"kind": "run_action", "label": "Push", "action": {"kind": "push"}})
    } else if matches!(action, "push" | "commit_push")
        && push_step["status"] == "pushed"
        && !is_default
        && branch.is_some()
    {
        json!({"kind": "run_action", "label": "Create PR", "action": {"kind": "create_pr"}})
    } else {
        json!({"kind": "none"})
    };
    let mut toast = title;
    toast["cta"] = cta;
    let result = json!({"action": action, "branch": branch_step, "commit": commit, "push": push_step, "pr": pr, "toast": toast});
    progress.queue("action_finished", json!({"result": result}));
    progress.flush().await;
    Ok(result)
}

/// Starts the action; its events arrive on the feed, then its exit.
pub fn start(input: Value) -> (mpsc::Receiver<Vec<Value>>, oneshot::Receiver<Exit>) {
    let (tx, rx) = mpsc::channel(64);
    let (exit_tx, exit_rx) = oneshot::channel();
    tokio::spawn(async move {
        let cwd = input["cwd"].as_str().unwrap_or_default().to_owned();
        let mut progress = Progress {
            tx: &tx,
            base: json!({"actionId": input["actionId"], "cwd": cwd, "action": input["action"]}),
            pending: Vec::new(),
        };
        let mut phase = None;
        let outcome = run(&input, &mut progress, &mut phase).await;
        let broadcaster = super::broadcaster::get();
        let exit = match outcome {
            Ok(_) => Exit::Success { value: Value::Null },
            Err(error) => {
                // Events emitted before the failure go out on their own, as T3's do.
                progress.flush().await;
                progress.queue(
                    "action_failed",
                    json!({"phase": phase, "message": error.message()}),
                );
                progress.flush().await;
                Exit::Failure {
                    cause: vec![CauseReason::Fail {
                        error: error.to_wire(&cwd),
                    }],
                }
            }
        };
        broadcaster.refresh_in_background(&cwd);
        drop(progress);
        drop(tx);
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
}
