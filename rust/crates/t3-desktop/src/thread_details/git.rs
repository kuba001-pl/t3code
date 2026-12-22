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
use crate::menu;
use crate::theme::Theme;
use crate::toast::{Kind, Toast};
use crate::ui::{host_mark, icon, tip};

/// `GIT_ACTION_SUCCESS_VISIBLE_MS`.
const SUCCESS_VISIBLE: Duration = Duration::from_secs(10);

/// One stacked action to run.
#[derive(Clone, Debug)]
pub struct Run {
    pub action: Action,
    pub message: String,
    /// `None` commits every changed file.
    pub files: Option<Vec<String>>,
    pub feature_branch: bool,
    /// The branch the user saw; the server refuses another.
    pub expected_branch: Option<String>,
}

impl Run {
    pub fn new(action: Action) -> Self {
        Self {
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
            (Some(hook), _) => format!("Running {hook}..."),
            (None, Some(phase)) => phase.clone(),
            (None, None) if self.pull => "Pulling latest changes...".into(),
            (None, None) => "Starting source control action...".into(),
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

    pub fn is_running(&self, folder: &str) -> bool {
        self.running.contains_key(folder)
    }
}

fn failed(title: &'static str, error: String, cx: &mut gpui_kit::App) {
    crate::toast::show(Toast::new(Kind::Error, title).description(error), cx);
}

impl ThreadDetails {
    pub fn git_status(&self, cx: &gpui_kit::App) -> Option<Status> {
        let status = &self.toolbar.read(cx).status;
        Status::of(status.local.as_ref(), status.remote.as_ref())
    }

    fn git_folder(&self, cx: &gpui_kit::App) -> Option<String> {
        self.toolbar.read(cx).folder().map(str::to_owned)
    }

    /// `runGitActionWithToast`: asks first when it would push the default branch.
    pub fn run_git(&mut self, run: Run, cx: &mut Context<Self>) {
        let Some(status) = self.git_status(cx) else {
            return;
        };
        if run.action != Action::Commit
            && status.default_ref
            && let Some(branch) = status.branch.clone()
        {
            cx.emit(Request::DefaultBranch(Pending {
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
        let (Some(folder), Some(client)) = (self.git_folder(cx), session.client().cloned()) else {
            return;
        };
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
            Err(error) => return failed("Action failed", error.to_string(), cx),
        };
        self.runner.success = None;
        let terms = self.git_status(cx).unwrap_or_default().terms();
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
            let _ = this.update(cx, |this, cx| this.finished(key, run, terms, outcome, cx));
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
                    let shown = this.git_folder(cx).as_ref() == Some(&folder);
                    if shown {
                        cx.notify();
                    }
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
        folder: String,
        run: Run,
        terms: git_logic::Terms,
        outcome: Result<Value, String>,
        cx: &mut Context<Self>,
    ) {
        self.runner.running.remove(&folder);
        self.refresh_status(&folder, cx);
        cx.notify();
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                if self.runner.message.is_empty() {
                    self.runner.message = run.message;
                }
                return failed("Action failed", error, cx);
            }
        };
        if result["commit"]["status"] == "created" {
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
            self.succeed(folder, format!("Created {}", terms.short), None, cx);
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
        self.session.update(cx, |session, cx| {
            session.rpc("vcs.refreshStatus", input, cx, |_, _, _| {});
        });
    }

    fn pull(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.git_folder(cx) else {
            return;
        };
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
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.rpc("vcs.pull", json!({"cwd": folder}), cx, move |_, result, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.runner.running.remove(&folder);
                    this.refresh_status(&folder, cx);
                    cx.notify();
                    let reply = match result {
                        Ok(reply) => reply,
                        Err(error) => return failed("Pull failed", error, cx),
                    };
                    let branch = reply["refName"].as_str().unwrap_or_default();
                    let (title, detail) = if reply["status"] == "pulled" {
                        let from = reply["upstreamRef"].as_str().unwrap_or("upstream");
                        ("Pulled", format!("Updated {branch} from {from}"))
                    } else {
                        let detail = format!("{branch} is already synchronized.");
                        ("Already up to date", detail)
                    };
                    this.succeed(folder, title.into(), Some(detail), cx);
                });
            });
        });
    }

    fn init_git(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.git_folder(cx) else {
            return;
        };
        if !self.runner.initializing.insert(folder.clone()) {
            return;
        }
        cx.notify();
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.rpc("vcs.init", json!({"cwd": folder}), cx, move |_, result, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.runner.initializing.remove(&folder);
                    this.refresh_status(&folder, cx);
                    cx.notify();
                });
                if let Err(error) = result {
                    failed("Git initialization failed", error, cx);
                }
            });
        });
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
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.rpc("review.getDiffPreview", input, cx, move |_, result, cx| {
                let source = result.ok().and_then(|preview| {
                    let sources = preview["sources"].as_array()?;
                    let found = sources.iter().find(|s| s["kind"] == "branch-range")?;
                    Some(found.clone())
                });
                let _ = this.update(cx, |this, cx| {
                    if this.preview_for == key {
                        this.preview = source.map(|source| (folder, source));
                        cx.notify();
                    }
                });
            });
        });
    }

    fn run_quick(&mut self, quick: Quick, cx: &mut Context<Self>) {
        match quick {
            Quick::Run(action) => self.run_git(Run::new(action), cx),
            Quick::Pull => self.pull(cx),
            Quick::Publish => cx.emit(Request::Publish),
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
        if !toolbar.is_repo() {
            return show_actions.then(|| self.init_row(&folder, theme, cx));
        }
        let status = self.git_status(cx);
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
        let progress = self.runner.running.get(&folder);
        let success = self.runner.success.as_ref().filter(|s| s.folder == folder);
        let actions = (show_actions && (full || progress.is_some() || success.is_some()))
            .then(|| match (progress, success) {
                (Some(progress), _) => progress_row(progress, theme),
                (None, success) => {
                    let success = success.map(|s| (s.title.clone(), s.detail.clone()));
                    self.action_row(status.as_ref(), &quick, success, &folder, theme, cx)
                }
            });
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

    fn init_row(&self, folder: &str, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let pending = self.runner.initializing.contains(folder);
        rows::row("details-init-git", theme)
            .child(icon("git-branch-plus", px(14.), theme.muted_foreground))
            .child(rows::label(if pending {
                "Initializing..."
            } else {
                "Initialize Git"
            }))
            .when(pending, |row| row.opacity(0.64))
            .on_click(cx.listener(|this, _, _, cx| this.init_git(cx)))
            .into_any_element()
    }

    fn action_row(
        &self,
        status: Option<&Status>,
        quick: &git_logic::QuickAction,
        success: Option<(String, Option<String>)>,
        folder: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ink = theme.muted_foreground;
        let host = status.and_then(|status| status.host.as_deref());
        let half = match success {
            Some((title, detail)) => {
                multiline("details-git", theme)
                    .opacity(0.64)
                    .child(icon("check", px(14.), crate::pr_detail::render::emerald(theme)))
                    .child(two_lines(title, detail, theme))
            }
            None => {
                let glyph = match (quick.kind, quick.label.as_str()) {
                    (Quick::Run(Action::Commit), _) | (Quick::Hint, "Commit") => {
                        icon("git-commit-horizontal", px(16.), ink).into_any_element()
                    }
                    (Quick::Publish | Quick::Run(Action::Push | Action::CommitPush), _)
                    | (Quick::Hint, "Push") => {
                        icon("cloud-upload", px(16.), ink).into_any_element()
                    }
                    (Quick::Pull, _) => icon("cloud-download", px(16.), ink).into_any_element(),
                    (Quick::Hint, _) => icon("info", px(16.), ink).into_any_element(),
                    (Quick::Run(_), _) => pr_mark(host, theme),
                };
                let kind = quick.kind;
                rows::primary("details-git", theme)
                    .child(glyph)
                    .child(rows::label(quick.label.clone()))
                    .tooltip(tip(
                        quick.hint.clone().unwrap_or_else(|| quick.label.clone()),
                    ))
                    .map(|half| {
                        if kind == Quick::Hint {
                            half.opacity(0.64).cursor_not_allowed()
                        } else {
                            half.on_click(
                                cx.listener(move |this, _, _, cx| this.run_quick(kind, cx)),
                            )
                        }
                    })
            }
        };
        let items = git_logic::menu_items(status, false);
        let detached = status.is_some_and(|s| s.branch.is_none());
        let behind = status.is_some_and(|s| {
            s.branch.is_some() && !s.changes && s.behind > 0 && s.ahead == 0
        });
        let publish = status.is_some_and(|s| !s.primary_remote);
        let usable =
            publish || detached || behind || items.iter().any(|item| item.disabled.is_none());
        let open = self.menu == Some(Menu::Git) && usable;
        let refreshed = folder.to_owned();
        self.split(half, Menu::Git, "Git action options", usable, theme, cx)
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
                let body = Self::git_menu(&items, status, publish, detached, behind, theme, cx);
                anchor.child(self.row_menu(body, theme, cx))
            })
            .into_any_element()
    }

    /// The git menu asks for a fresh status when it opens.
    pub(super) fn git_menu_opened(&self, cx: &mut Context<Self>) {
        if let Some(folder) = self.git_folder(cx) {
            self.refresh_status(&folder, cx);
        }
    }

    fn git_menu(
        items: &[git_logic::MenuItem],
        status: Option<&Status>,
        publish: bool,
        detached: bool,
        behind: bool,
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
                    .child(div().mx(px(-2.)).child(mark))
                    .child(item.label.clone())
                    .map(|row| match item.disabled.clone() {
                        Some(reason) => row
                            .opacity(0.64)
                            .cursor_not_allowed()
                            .tooltip(tip(reason)),
                        None => row.on_click(cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            if action == Action::Commit {
                                cx.emit(Request::Commit);
                            } else {
                                this.run_git(Run::new(action), cx);
                            }
                        })),
                    }),
            );
        }
        if publish {
            body = body.child(
                menu::row("details-git-publish", theme)
                    .child(div().mx(px(-2.)).child(glyph("cloud-upload")))
                    .child("Publish repository...")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_menu(cx);
                        cx.emit(Request::Publish);
                    })),
            );
        }
        let notice = |text: String| {
            div()
                .px_2()
                .py(px(6.))
                .text_xs()
                .line_height(px(16.))
                .text_color(theme.warning)
                .child(text)
        };
        body.when(detached, |body| {
            let long = status.map_or("pull request", |status| status.terms().long);
            body.child(notice(format!(
                "Detached HEAD: create and check out a branch to enable push and {long} actions."
            )))
        })
        .when(behind, |body| {
            body.child(notice("Behind upstream. Pull/rebase first.".into()))
        })
    }
}

/// The host's mark, or a pull request glyph before the host is known.
fn pr_mark(host: Option<&str>, theme: &Theme) -> AnyElement {
    match host {
        Some(kind) if kind != "unknown" => host_mark(kind, px(16.), theme.muted_foreground),
        _ => icon("git-pull-request", px(16.), theme.muted_foreground).into_any_element(),
    }
}

/// `part="primary" multiline`: the row grows by a line of output.
fn multiline(id: &'static str, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    rows::plain(id, theme)
        .flex_1()
        .min_w_0()
        .h_auto()
        .min_h(px(32.))
        .py(px(6.))
        .gap(px(12.))
        .items_start()
}

fn two_lines(title: String, detail: Option<String>, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id("lines")
        .flex_1()
        .min_w_0()
        .child(div().truncate().child(title))
        .children(detail.clone().map(|detail| {
            div()
                .pt(px(2.))
                .truncate()
                .text_size(px(11.))
                .line_height(px(16.))
                .font_weight(FontWeight::NORMAL)
                .text_color(theme.muted_foreground)
                .child(detail)
        }))
        .when_some(detail, |lines, detail| lines.tooltip(tip(detail)))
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
        .child(icon("loader-circle", px(16.), theme.muted_foreground).mx(px(-2.)))
        .child(two_lines(progress.status(), output, theme))
        .children(elapsed.map(|elapsed| {
            div()
                .flex_none()
                .text_size(px(11.))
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
        Some(base) => format!("vs {base}"),
        None => "Uncommitted".to_owned(),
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
        .child(icon("file-diff", px(16.), muted))
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_baseline()
                .gap(px(6.))
                .child(div().flex_none().child("Changes"))
                .child(
                    div()
                        .id("against")
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(muted)
                        .tooltip(tip(against.clone()))
                        .child(against),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .ml_auto()
                        .pl_2()
                        .gap_2()
                        .font_family(crate::assets::MONO_FONT)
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
