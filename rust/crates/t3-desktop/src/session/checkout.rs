//! Checking a pull request out for a new thread (`startHandoff`, `prepareDraftCheckout`), with a
//! task for its composer or without one.

use std::time::Duration;

use gpui_kit::{Context, EventEmitter};
use serde_json::{Value, json};

use super::Session;
use crate::i18n::t;
use crate::pr_detail::PrRef;
use crate::thread_details::git_logic::Terms;
use crate::toast::{Kind, Toast};
use crate::ui::host_of_url;

/// What a checkout is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Conflicts,
    Findings,
    /// The branch alone, in a folder of its own or in the repository's.
    Worktree,
    Local,
}

/// Text for the open thread's composer (`writeHandoffToComposer`).
pub struct ComposeTask(pub String);

impl EventEmitter<ComposeTask> for Session {}

impl Session {
    /// Writes a task in the open thread's composer, to be read over and sent.
    pub fn compose_task(&mut self, task: String, cx: &mut Context<Self>) {
        cx.emit(ComposeTask(task));
        let toast = Toast::new(Kind::Success, t("Added to the composer"))
            .description(t("The task is in the composer. Read it over, then send."));
        crate::toast::show(toast, cx);
    }

    /// Checks the pull request's branch out for a new draft, which starts with `task`.
    pub fn check_out_pull(
        &mut self,
        detail: &Value,
        why: Why,
        task: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let key = PrRef::of(detail).map(|reference| reference.key());
        let (Some(key), Some(project), None) =
            (key, detail["projectId"].as_str(), &self.pull_checkout)
        else {
            return;
        };
        let url = detail["url"].as_str().unwrap_or_default().to_owned();
        let project = project.to_owned();
        let term = Terms::of(host_of_url(&url)).term;
        let cwd = detail["workspaceRoot"].as_str().map(str::to_owned);
        let cwd = cwd.or_else(|| self.project_root(&project));
        self.pull_checkout = Some((key, why));
        let toast = format!("handoff-{url}");
        let preparing = tr!("Preparing the pull request checkout...", term);
        crate::toast::show(
            Toast::new(Kind::Info, preparing)
                .id(toast.clone())
                .timeout(Duration::from_secs(3600)),
            cx,
        );
        let mut projects = self.shell.projects.iter();
        let on = projects.find(|shell| shell.id == project);
        let server = on.map_or(self.current, |shell| shell.server);
        self.start_draft_on(server, project, cx);
        let draft = self.selection.clone();
        let input = json!({
            "cwd": cwd,
            "reference": url,
            "mode": if why == Why::Local { "local" } else { "worktree" },
            "threadId": self.surface_thread_id(),
        });
        let answer = self.send_request(self.current, "git.preparePullRequestThread", input);
        cx.spawn(async move |this, cx| {
            let result = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.pull_checkout = None;
                cx.notify();
                let done = match result.and_then(|reply| prepared(&reply)) {
                    Ok((branch, worktree, on_head)) => {
                        // Another page may have opened meanwhile; its composer stays as it is.
                        let shown = this.selection == draft;
                        let with_task = task.is_some();
                        if shown {
                            this.start_on_branch(branch, worktree, cx);
                            if let Some(task) = task {
                                cx.emit(ComposeTask(task));
                            }
                        }
                        ready(why, on_head, with_task, term)
                    }
                    Err(error) => Toast::new(
                        Kind::Error,
                        tr!("Could not prepare the pull request checkout", term),
                    )
                    .description(error),
                };
                crate::toast::show(done.id(toast), cx);
            });
        })
        .detach();
    }
}

fn prepared(reply: &Value) -> Result<(String, Option<String>, bool), String> {
    let branch = reply["branch"].as_str();
    Ok((
        branch.ok_or("The checkout has no branch.")?.to_owned(),
        reply["worktreePath"].as_str().map(str::to_owned),
        reply["isOnPullRequestHead"] != false,
    ))
}

fn ready(why: Why, on_head: bool, with_task: bool, term: &'static str) -> Toast {
    if !on_head {
        let title = t("Checked out, but not confirmed on the latest commit");
        return Toast::new(Kind::Warning, title).description(tr!(
            "This checkout could not be confirmed at the pull request's latest commit, so its code may differ. Local commits or uncommitted work keep a checkout where it is.",
            term
        ));
    }
    if with_task {
        return Toast::new(Kind::Success, t("Checkout ready"))
            .description(t("The task is in the composer. Read it over, then send."));
    }
    if why == Why::Local {
        return Toast::new(Kind::Success, t("Checked out here")).description(tr!(
            "This repository is on the pull request's branch, with a thread open on it.",
            term
        ));
    }
    Toast::new(Kind::Success, t("Checked out")).description(tr!(
        "The pull request is in its own worktree, with a thread open on it.",
        term
    ))
}
