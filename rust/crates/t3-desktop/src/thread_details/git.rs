//! Running git from the card (`GitActionsControl.tsx`): the row with the next step, its menu and
//! progress, and the Changes row.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, div, px,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;

use super::git_logic::{self, Action, Quick, Status};
use super::{Menu, Request, ThreadDetails, rows};
use crate::bridge::{self, Pump};
use crate::diff::view::{addition_foreground, compact_count, deletion_foreground};
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::session::request;
use crate::theme::Theme;
use crate::toast::{Kind, Toast};
use crate::ui::{Tipped, host_mark, icon};

/// `GIT_ACTION_SUCCESS_VISIBLE_MS`.
const SUCCESS_VISIBLE: Duration = Duration::from_secs(10);

/// One stacked action to run.
#[derive(Clone, Debug)]
pub struct Run {
    /// The thread's own folder, or one of its repositories.
    pub folder: String,
    pub action: Action,
    pub message: String,
    /// `None` commits every changed file.
    pub files: Option<Vec<String>>,
    pub feature_branch: bool,
    /// The branch the user saw; the server refuses another.
    pub expected_branch: Option<String>,
}

impl Run {
    pub fn new(action: Action, folder: String) -> Self {
        Self {
            folder,
            action,
            message: String::new(),
            files: None,
            feature_branch: false,
            expected_branch: None,
        }
    }
}

/// A push to the default branch that waits for an answer.
#[derive(Clone, Debug)]
pub struct Pending {
    pub folder: String,
    pub action: Action,
    pub branch: String,
    pub commits: bool,
    pub terms: git_logic::Terms,
}

struct Progress {
    pull: bool,
    phase: Option<String>,
    hook: Option<String>,
    output: Option<String>,
    started: Option<Instant>,
    _pump: Option<Pump>,
    _tasks: Vec<Task<()>>,
}

impl Progress {
    fn status(&self) -> String {
        match (&self.hook, &self.phase) {
            (Some(hook), _) => tr!("Running {hook}...", hook),
            (None, Some(phase)) => phase.clone(),
            (None, None) if self.pull => t("Pulling latest changes...").into(),
            (None, None) => t("Starting source control action...").into(),
        }
    }

    fn apply(&mut self, event: &Value) {
        let text = |key: &str| event[key].as_str().map(str::to_owned);
        match event["kind"].as_str() {
            Some("phase_started") => {
                self.phase = text("label");
                self.hook = None;
                self.output = None;
                self.started = Some(Instant::now());
            }
            Some("hook_started") => {
                self.hook = text("hookName");
                self.output = None;
                self.started = Some(Instant::now());
            }
            Some("hook_output") => {
                self.output = text("text").filter(|line| !line.trim().is_empty());
            }
            Some("hook_finished") => {
                self.hook = None;
                self.output = None;
            }
            _ => {}
        }
    }
}

struct Success {
    folder: String,
    title: String,
    detail: Option<String>,
    _expiry: Task<()>,
}

/// What git is doing in each folder, and the commit dialog's fields between tries.
#[derive(Default)]
pub struct Runner {
    running: HashMap<String, Progress>,
    initializing: HashSet<String>,
    success: Option<Success>,
    /// The folder `message` and `excluded` belong to.
    drafted_in: String,
    /// A message whose commit failed, offered again.
    pub message: String,
    /// Files unticked in the commit dialog.
    pub excluded: HashSet<String>,
}

impl Runner {
    pub fn clear_result(&mut self) {
        self.success = None;
        self.message.clear();
        self.excluded.clear();
    }

    /// Another folder starts with an empty message and every file ticked.
    pub fn draft_in(&mut self, folder: &str) {
        if self.drafted_in != folder {
            folder.clone_into(&mut self.drafted_in);
            self.message.clear();
            self.excluded.clear();
        }
    }

    pub fn is_running(&self, folder: &str) -> bool {
        self.running.contains_key(folder)
    }
}

fn failed(title: &'static str, error: String, cx: &mut gpui_kit::App) {
    crate::toast::show(Toast::new(Kind::Error, title).description(error), cx);
}

impl ThreadDetails {
    pub fn git_status(&self, folder: &str, cx: &gpui_kit::App) -> Option<Status> {
        let toolbar = self.toolbar.read(cx);
        let status = if toolbar.folder() == Some(folder) {
            &toolbar.status
        } else {
            self.repositories.status(folder)?
        };
        Status::of(status.local.as_ref(), status.remote.as_ref())
    }

    pub(super) fn git_folder(&self, cx: &gpui_kit::App) -> Option<String> {
        self.toolbar.read(cx).folder().map(str::to_owned)
    }

    /// `runGitActionWithToast`: asks first when it would push the default branch.
    pub fn run_git(&mut self, run: Run, cx: &mut Context<Self>) {
        let Some(status) = self.git_status(&run.folder, cx) else {
            return;
        };
        if run.action != Action::Commit
            && status.default_ref
            && let Some(branch) = status.branch.clone()
        {
            cx.emit(Request::DefaultBranch(Pending {
                folder: run.folder,
                action: run.action,
                branch,
                commits: run.action.can_commit() && status.changes,
                terms: status.terms(),
            }));
            return;
        }
        self.start(run, cx);
    }

    /// Runs `git.runStackedAction` and follows its progress.
    pub fn start(&mut self, run: Run, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let Some(client) = session.client().cloned() else {
            return;
        };
        let folder = run.folder.clone();
        if self.runner.is_running(&folder) {
            return;
        }
        let mut input = json!({
            "actionId": uuid::Uuid::new_v4().to_string(),
            "cwd": folder,
            "action": run.action.wire(),
        });
        if !run.message.is_empty() {
            input["commitMessage"] = json!(run.message);
        }
        if run.feature_branch {
            input["featureBranch"] = json!(true);
        }
        if let Some(branch) = &run.expected_branch {
            input["expectedBranch"] = json!(branch);
        }
        if let Some(files) = &run.files {
            input["filePaths"] = json!(files);
        }
        if let Some(thread) = session.surface_thread_id() {
            input["threadId"] = json!(thread);
        }
        if let Some(project) = session.current_project(cx) {
            input["projectId"] = json!(project);
        }
        let stream = match client.stream_once::<Value>("git.runStackedAction", input) {
            Ok(stream) => stream,
            Err(error) => return failed(t("Action failed"), error.to_string(), cx),
        };
        self.runner.success = None;
        let terms = self.git_status(&folder, cx).unwrap_or_default().terms();
        let (pump, mut rx) = bridge::pump(stream);
        let key = folder.clone();
        let follow = cx.spawn(async move |this, cx| {
            let mut outcome = Err("The action ended without a result.".to_owned());
            while let Some(batch) = rx.recv().await {
                let mut events = Vec::new();
                for event in batch {
                    match event {
                        Ok(StreamEvent::Item(event)) => match event["kind"].as_str() {
                            Some("action_finished") => outcome = Ok(event["result"].clone()),
                            Some("action_failed") => {
                                let message = event["message"].as_str().unwrap_or_default();
                                outcome = Err(message.to_owned());
                            }
                            _ => events.push(event),
                        },
                        Ok(StreamEvent::Resubscribed) => {}
                        Err(error) if outcome.is_err() => outcome = Err(error.to_string()),
                        Err(_) => {}
                    }
                }
                let shown = this.update(cx, |this, cx| {
                    if let Some(progress) = this.runner.running.get_mut(&key) {
                        for event in &events {
                            progress.apply(event);
                        }
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| this.finished(run, terms, outcome, cx));
        });
        let progress = Progress {
            pull: false,
            phase: None,
            hook: None,
            output: None,
            started: None,
            _pump: Some(pump),
            _tasks: vec![follow, Self::tick(folder.clone(), cx)],
        };
        self.runner.running.insert(folder, progress);
        cx.notify();
    }

    /// Redraws the elapsed time once a second while the folder's action runs.
    fn tick(folder: String, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let running = this.update(cx, |this, cx| {
                    cx.notify();
                    this.runner.is_running(&folder)
                });
                if !running.unwrap_or(false) {
                    return;
                }
            }
        })
    }

    fn finished(
        &mut self,
        run: Run,
        terms: git_logic::Terms,
        outcome: Result<Value, String>,
        cx: &mut Context<Self>,
    ) {
        let folder = run.folder;
        self.runner.running.remove(&folder);
        self.refresh_status(&folder, cx);
        cx.notify();
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                if self.runner.message.is_empty() {
                    self.runner.draft_in(&folder);
                    self.runner.message = run.message;
                }
                return failed(t("Action failed"), error, cx);
            }
        };
        if result["commit"]["status"] == "created" && self.runner.drafted_in == folder {
            self.runner.excluded.clear();
        }
        let shown = self.git_folder(cx).as_ref() == Some(&folder);
        if result["branch"]["status"] == "created"
            && let Some(branch) = result["branch"]["name"].as_str().filter(|_| shown)
        {
            let branch = branch.to_owned();
            self.toolbar
                .update(cx, |toolbar, cx| toolbar.follow_created(branch, cx));
        }
        let text = |key: &str| result["toast"][key].as_str().map(str::to_owned);
        if result["pr"]["status"] == "created" {
            self.succeed(folder, tr!("Created PR", term = terms.term), None, cx);
        } else {
            let title = text("title").unwrap_or_default();
            self.succeed(folder, title, text("description"), cx);
        }
    }

    fn succeed(
        &mut self,
        folder: String,
        title: String,
        detail: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let expiry = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SUCCESS_VISIBLE).await;
            let _ = this.update(cx, |this, cx| {
                this.runner.success = None;
                cx.notify();
            });
        });
        self.runner.success = Some(Success {
            folder,
            title,
            detail,
            _expiry: expiry,
        });
        cx.notify();
    }

    /// `vcs.refreshStatus`; the answer comes on the status stream.
    fn refresh_status(&self, folder: &str, cx: &mut Context<Self>) {
        let input = json!({"cwd": folder, "omitResult": true});
        request(&self.session, "vcs.refreshStatus", input, cx, |_, _, _| {});
    }

    fn pull(&mut self, folder: String, cx: &mut Context<Self>) {
        self.runner.success = None;
        let progress = Progress {
            pull: true,
            phase: None,
            hook: None,
            output: None,
            started: Some(Instant::now()),
            _pump: None,
            _tasks: vec![Self::tick(folder.clone(), cx)],
        };
        self.runner.running.insert(folder.clone(), progress);
        cx.notify();
        let input = json!({"cwd": folder});
        request(
            &self.session,
            "vcs.pull",
            input,
            cx,
            move |this: &mut Self, result, cx| {
                this.runner.running.remove(&folder);
                this.refresh_status(&folder, cx);
                cx.notify();
                let reply = match result {
                    Ok(reply) => reply,
                    Err(error) => return failed(t("Pull failed"), error, cx),
                };
                let branch = reply["refName"].as_str().unwrap_or_default();
                let (title, detail) = if reply["status"] == "pulled" {
                    let from = reply["upstreamRef"].as_str().unwrap_or("upstream");
                    (
                        t("Pulled"),
                        tr!("Updated {ref} from {upstream}", ref = branch, upstream = from),
                    )
                } else {
                    let detail = tr!("{ref} is already synchronized.", ref = branch);
                    (t("Already up to date"), detail)
                };
                this.succeed(folder, title.into(), Some(detail), cx);
            },
        );
    }

    fn init_git(&mut self, folder: String, cx: &mut Context<Self>) {
        if !self.runner.initializing.insert(folder.clone()) {
            return;
        }
        cx.notify();
        let input = json!({"cwd": folder});
        request(
            &self.session,
            "vcs.init",
            input,
            cx,
            move |this: &mut Self, result, cx| {
                this.runner.initializing.remove(&folder);
                this.refresh_status(&folder, cx);
                cx.notify();
                if let Err(error) = result {
                    failed(t("Git initialization failed"), error, cx);
                }
            },
        );
    }

    /// Reads the branch comparison the Changes row counts, once per state of the repository.
    pub(super) fn load_preview(&mut self, cx: &mut Context<Self>) {
        let whitespace = crate::settings::store::client_value("diffIgnoreWhitespace", cx)
            .as_bool()
            .unwrap_or(true);
        let toolbar = self.toolbar.read(cx);
        let Some(folder) = toolbar.folder().map(str::to_owned) else {
            self.preview = None;
            self.preview_for.clear();
            return;
        };
        let local = toolbar.status.local.as_ref();
        let Some(local) = local.filter(|_| toolbar.is_repo() && !toolbar.is_scratch(cx)) else {
            return;
        };
        let key = format!(
            "{folder}\n{whitespace}\n{}\n{}\n{}",
            local["refName"], local["workingTree"], local["branchChanges"]
        );
        if self.preview_for == key {
            return;
        }
        if self.preview.as_ref().is_some_and(|(at, _)| *at != folder) {
            self.preview = None;
        }
        self.preview_for.clone_from(&key);
        let input = json!({
            "cwd": folder,
            "ignoreWhitespace": whitespace,
            "metadataOnly": true,
            "sourceKind": "branch-range",
        });
        let method = "review.getDiffPreview";
        request(
            &self.session,
            method,
            input,
            cx,
            move |this: &mut Self, result, cx| {
                if this.preview_for != key {
                    return;
                }
                this.preview = result.ok().and_then(|preview| {
                    let sources = preview["sources"].as_array()?;
                    let found = sources.iter().find(|s| s["kind"] == "branch-range")?;
                    Some((folder, found.clone()))
                });
                cx.notify();
            },
        );
    }

    fn run_quick(&mut self, quick: Quick, folder: String, cx: &mut Context<Self>) {
        match quick {
            Quick::Run(action) => self.run_git(Run::new(action, folder), cx),
            Quick::Pull => self.pull(folder, cx),
            Quick::Publish => cx.emit(Request::Publish(folder)),
            Quick::Hint => {}
        }
    }

    /// The git and Changes rows.
    pub(super) fn git(
        &mut self,
        full: bool,
        show_actions: bool,
        show_changes: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let toolbar = self.toolbar.read(cx);
        let folder = toolbar.folder()?.to_owned();
        if toolbar.is_scratch(cx) {
            return None;
        }
        if !self.folder_is_repo(cx) {
            // A plain folder that tracks repositories is not asked to become one itself.
            return (show_actions && !self.tracks_folders(cx) && self.task_folder().is_none())
                .then(|| self.init_row(&folder, theme, cx));
        }
        let status = self.git_status(&folder, cx);
        let busy = self.runner.is_running(&folder);
        let quick = git_logic::quick_action(status.as_ref(), busy);
        let preview = self.preview.as_ref().filter(|(at, _)| *at == folder);
        let totals = git_logic::changes(
            self.toolbar.read(cx).status.local.as_ref(),
            preview.map(|(_, source)| source),
        );
        let changed = totals
            .as_ref()
            .is_some_and(|totals| totals.insertions > 0 || totals.deletions > 0);
        // A fresh draft or a thread with no turns has no git rows until there is work.
        if self.is_quiet(cx) && !busy && quick.kind == Quick::Hint && !changed {
            return None;
        }
        let reports = busy || (self.runner.success.as_ref()).is_some_and(|s| s.folder == folder);
        let actions = (show_actions && (full || reports))
            .then(|| self.actions(status.as_ref(), &folder, Menu::Git, theme, cx));
        let changes = show_changes.then(|| changes_row(totals.unwrap_or_default(), theme, cx));
        (actions.is_some() || changes.is_some()).then(|| {
            div()
                .flex()
                .flex_col()
                .children(actions)
                .children(changes)
                .into_any_element()
        })
    }

    /// The git row of one folder: its next step, what runs, or what it did.
    pub(super) fn actions(
        &self,
        status: Option<&Status>,
        folder: &str,
        menu: Menu,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(progress) = self.runner.running.get(folder) {
            return progress_row(progress, theme);
        }
        let mut quick = git_logic::quick_action(status, false);
        if self.source_control_denied(cx) {
            quick.kind = Quick::Hint;
            quick.hint = Some(t("This connection cannot change source control.").into());
        }
        let success = self.runner.success.as_ref().filter(|s| s.folder == folder);
        let success = success.map(|s| (s.title.clone(), s.detail.clone()));
        self.action_row(status, &quick, success, folder, menu, cx)
    }

    fn source_control_denied(&self, cx: &Context<Self>) -> bool {
        self.session.read(cx).grants.deny("source-control:write")
    }

    /// `quietUntilWork`: a draft, or a thread no turn has run in.
    fn is_quiet(&self, cx: &Context<Self>) -> bool {
        let session = self.session.read(cx);
        match session.surface_thread_id() {
            Some(id) => {
                let thread = session.shell.threads.get(&id);
                thread.is_some_and(|thread| {
                    thread.latest_run_id.is_none() && thread.active_run_id.is_none()
                })
            }
            None => true,
        }
    }

    pub(super) fn init_row(
        &self,
        folder: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let folder = folder.to_owned();
        let pending = self.runner.initializing.contains(&folder);
        let denied = self.source_control_denied(cx);
        rows::row("details-init-git", theme)
            .child(icon("git-branch-plus", dp(14.), theme.muted_foreground))
            .child(
                rows::label(if pending {
                    t("Initializing...")
                } else {
                    t("Initialize Git")
                })
                .ml(dp(2.)),
            )
            .when_else(
                pending || denied,
                |row| row.opacity(0.64),
                |row| {
                    row.on_click(
                        cx.listener(move |this, _, _, cx| this.init_git(folder.clone(), cx)),
                    )
                },
            )
            .into_any_element()
    }

    fn action_row(
        &self,
        status: Option<&Status>,
        quick: &git_logic::QuickAction,
        success: Option<(String, Option<String>)>,
        folder: &str,
        own_menu: Menu,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &crate::ui::theme(cx).clone();
        let ink = theme.muted_foreground;
        let host = status.and_then(|status| status.host.as_deref());
        let half = match success {
            Some((title, detail)) => multiline("details-git", theme)
                .opacity(0.64)
                .child(icon(
                    "check",
                    dp(14.),
                    crate::pr_detail::render::emerald(theme),
                ))
                .child(two_lines(title, detail, theme)),
            None => {
                let glyph = match (quick.kind, quick.label.as_str()) {
                    (Quick::Run(Action::Commit), _) | (Quick::Hint, "Commit") => {
                        icon("git-commit-horizontal", dp(16.), ink).into_any_element()
                    }
                    (Quick::Publish | Quick::Run(Action::Push | Action::CommitPush), _)
                    | (Quick::Hint, "Push") => {
                        icon("cloud-upload", dp(16.), ink).into_any_element()
                    }
                    (Quick::Pull, _) => icon("cloud-download", dp(16.), ink).into_any_element(),
                    (Quick::Hint, _) => icon("info", dp(16.), ink).into_any_element(),
                    (Quick::Run(_), _) => pr_mark(host, theme),
                };
                let kind = quick.kind;
                let target = folder.to_owned();
                rows::primary("details-git", theme)
                    .child(glyph)
                    .child(rows::label(quick.label.clone()))
                    .tip(quick.hint.clone().unwrap_or_else(|| quick.label.clone()))
                    .map(|half| {
                        if kind == Quick::Hint {
                            half.opacity(0.64).cursor_not_allowed()
                        } else {
                            half.on_click(cx.listener(move |this, _, _, cx| {
                                this.run_quick(kind, target.clone(), cx);
                            }))
                        }
                    })
            }
        };
        let mut items = git_logic::menu_items(status, false);
        let denied = self.source_control_denied(cx);
        if denied {
            for item in &mut items {
                item.disabled = quick.hint.clone();
            }
        }
        let detached = status.is_some_and(|s| s.branch.is_none());
        let behind = status
            .is_some_and(|s| s.branch.is_some() && !s.changes && s.behind > 0 && s.ahead == 0);
        let publish = !denied && status.is_some_and(|s| !s.primary_remote);
        let usable =
            publish || detached || behind || items.iter().any(|item| item.disabled.is_none());
        let open = self.menu == Some(own_menu) && usable;
        let refreshed = folder.to_owned();
        self.split(half, own_menu, t("Git action options"), usable, theme, cx)
            .id("details-git-row")
            // A disabled menu can't refresh on open, and edits elsewhere publish no status.
            .when(!usable, |row| {
                row.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        this.refresh_status(&refreshed, cx);
                    }
                }))
            })
            .when(open, |anchor| {
                let body = Self::git_menu(&items, status, folder, publish, detached, theme, cx)
                    .when(behind, |body| {
                        body.child(notice(
                            t("Behind upstream. Pull/rebase first.").into(),
                            theme,
                        ))
                    });
                anchor.child(self.row_menu(body, theme, cx))
            })
            .into_any_element()
    }

    /// The git menu asks for a fresh status when it opens.
    pub(super) fn git_menu_opened(&self, folder: Option<String>, cx: &mut Context<Self>) {
        if let Some(folder) = folder {
            self.refresh_status(&folder, cx);
        }
    }

    fn git_menu(
        items: &[git_logic::MenuItem],
        status: Option<&Status>,
        folder: &str,
        publish: bool,
        detached: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let ink = theme.muted_foreground.opacity(0.8);
        let host = status.and_then(|status| status.host.as_deref());
        let glyph = |name: &'static str| icon(name, px(16.), ink).into_any_element();
        let mut body = div();
        for (index, item) in items.iter().enumerate() {
            let action = item.action;
            let mark = match action {
                Action::Commit => glyph("git-commit-horizontal"),
                Action::Push => glyph("cloud-upload"),
                _ => pr_mark(host, theme),
            };
            body = body.child(
                menu::row(("details-git-item", index), theme)
                    .child(div().mx(dp(-2.)).child(mark))
                    .child(menu::Name(item.label.clone().into()))
                    .map(|row| match item.disabled.clone() {
                        Some(reason) => row.opacity(0.64).cursor_not_allowed().tip(reason),
                        None => {
                            let folder = folder.to_owned();
                            row.on_click(cx.listener(move |this, _, _, cx| {
                                this.close_menu(cx);
                                if action == Action::Commit {
                                    cx.emit(Request::Commit(folder.clone()));
                                } else {
                                    this.run_git(Run::new(action, folder.clone()), cx);
                                }
                            }))
                        }
                    }),
            );
        }
        if publish {
            let folder = folder.to_owned();
            body = body.child(
                menu::row("details-git-publish", theme)
                    .child(div().mx(dp(-2.)).child(glyph("cloud-upload")))
                    .child(menu::Name(t("Publish repository...").into()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        cx.emit(Request::Publish(folder.clone()));
                    })),
            );
        }
        body.when(detached, |body| {
            let term = status.map_or("pr", |status| status.terms().term);
            let text = tr!(
                "Detached HEAD: create and check out a branch to enable push and pull request actions.",
                term
            );
            body.child(notice(text, theme))
        })
    }
}

fn notice(text: String, theme: &Theme) -> gpui_kit::Div {
    div()
        .px_2()
        .py(dp(6.))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.warning)
        .child(text)
}

/// The host's mark, or a pull request glyph before the host is known.
fn pr_mark(host: Option<&str>, theme: &Theme) -> AnyElement {
    match host {
        Some(kind) if kind != "unknown" => host_mark(kind, dp(16.), theme.muted_foreground),
        _ => icon("git-pull-request", dp(16.), theme.muted_foreground).into_any_element(),
    }
}

/// `part="primary" multiline`: the row grows by a line of output.
fn multiline(id: &'static str, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    rows::plain(id, theme)
        .flex_1()
        .min_w_0()
        .h_auto()
        .min_h(dp(32.))
        .py(dp(6.))
        .gap(dp(12.))
        .items_start()
}

fn two_lines(
    title: String,
    detail: Option<String>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id("lines")
        .flex_1()
        .min_w_0()
        .child(div().truncate().child(title))
        .children(detail.clone().map(|detail| {
            div()
                .pt(dp(2.))
                .truncate()
                .text_size(dp(11.))
                .line_height(dp(16.))
                .font_weight(FontWeight::NORMAL)
                .text_color(theme.muted_foreground)
                .child(detail)
        }))
        .when_some(detail, Tipped::tip)
}

fn progress_row(progress: &Progress, theme: &Theme) -> AnyElement {
    let fill = if theme.is_dark() {
        gpui_kit::white().opacity(0.055)
    } else {
        gpui_kit::black().opacity(0.035)
    };
    let output = progress.output.clone().filter(|_| !progress.pull);
    let elapsed = progress
        .started
        .map(|started| git_logic::elapsed(started.elapsed().as_secs()));
    multiline("details-git-progress", theme)
        .bg(fill)
        .child(icon("loader-circle", dp(16.), theme.muted_foreground).mx(dp(-2.)))
        .child(two_lines(progress.status(), output, theme))
        .children(elapsed.map(|elapsed| {
            div()
                .flex_none()
                .text_size(dp(11.))
                .font_weight(FontWeight::NORMAL)
                .text_color(theme.muted_foreground)
                .child(elapsed)
        }))
        .into_any_element()
}

fn changes_row(
    totals: git_logic::Totals,
    theme: &Theme,
    cx: &mut Context<ThreadDetails>,
) -> AnyElement {
    let muted = theme.muted_foreground;
    let against = match &totals.base {
        Some(base) => tr!("vs {ref}", ref = base),
        None => t("Uncommitted").to_owned(),
    };
    let count = |sign: &str, value: u64, ink| {
        div()
            .text_color(if value > 0 { ink } else { muted })
            .child(format!(
                "{sign}{}",
                compact_count(usize::try_from(value).unwrap_or(usize::MAX))
            ))
    };
    rows::row("details-changes", theme)
        .child(icon("file-diff", dp(16.), muted))
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_baseline()
                .gap(dp(6.))
                .child(div().flex_none().child(t("Changes")))
                .child(
                    div()
                        .id("against")
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(muted)
                        .tip(against.clone())
                        .child(against),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .ml_auto()
                        .pl_2()
                        .gap_2()
                        // The mono face sits higher in the same line box.
                        .relative()
                        .top(dp(2.))
                        .font_family(crate::prefs::mono_font())
                        .child(count("+", totals.insertions, addition_foreground(theme)))
                        .child(count("-", totals.deletions, deletion_foreground(theme))),
                ),
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.close_menu(cx);
            cx.emit(Request::Diff);
        }))
        .into_any_element()
}
