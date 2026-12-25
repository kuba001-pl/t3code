//! The pull request detail panel (`PullRequestDetailPanel.tsx`): crumbs and actions, the header
//! (title, author, checkout command, branches, size), the Summary / Timeline / Code tabs (and
//! Guide with review guides on), the floating comment and review composer, and the actions menu
//! (link to thread, refresh, draft toggle, merge methods, open/copy, close or reopen, and watch
//! when it belongs to a thread).
//!
//! Not ported: the agent handoffs (Ask a question, Explain, Fix findings, Fix on a check or a
//! comment, Add to chat), stacks, auto-merge and merge queues, editing
//! the title/description/comments, label and reviewer pickers, the condensed header on scroll,
//! and inline review comments on the diff.

pub mod logic;
pub mod render;
mod timeline;

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::{
    App, AppContext, Context, Entity, EventEmitter, ScrollHandle, Subscription, Task, Window,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ThreadShell;

use crate::bridge;
use crate::i18n::t;
use crate::session::checkout::Why;
use crate::session::pull_routing::PullClient;
use crate::session::{Machine, Session};
use crate::voice::field::{Field, Target};

/// A pull request the panel reads (`PullRequestRef`).
#[derive(Clone, Debug, PartialEq)]
pub struct PrRef {
    pub project_id: String,
    pub host: Option<String>,
    pub repository: String,
    pub number: u64,
}

impl PrRef {
    /// `parsePullRequestUrl` for a project's link: GitHub's `/<owner>/<repo>/pull/<n>` or
    /// GitLab's `/<group>/<repo>/-/merge_requests/<n>`, with any anchor or query left off.
    pub fn from_url(project_id: &str, url: &str) -> Option<Self> {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        let rest = rest.split(['#', '?']).next()?;
        let (host, path) = rest.split_once('/')?;
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let (repository, number) = match parts.as_slice() {
            [owner, repo, "pull", number, ..] => (format!("{owner}/{repo}"), number),
            // Forgejo and Bitbucket.
            [owner, repo, "pulls" | "pull-requests", number, ..] if host != "github.com" => {
                (format!("{owner}/{repo}"), number)
            }
            [scope @ .., "-", "merge_requests", number] if scope.len() >= 2 => {
                (scope.join("/"), number)
            }
            _ => return None,
        };
        Some(Self {
            project_id: project_id.to_owned(),
            host: Some(host.to_lowercase()),
            repository,
            number: number.parse().ok()?,
        })
    }

    pub fn of(entry: &Value) -> Option<Self> {
        Some(Self {
            project_id: entry["projectId"].as_str()?.to_owned(),
            host: entry["host"].as_str().map(str::to_owned),
            repository: entry["repository"].as_str()?.to_owned(),
            number: entry["number"].as_u64()?,
        })
    }

    pub fn input(&self) -> Value {
        let mut input = json!({
            "projectId": self.project_id,
            "repository": self.repository,
            "number": self.number,
        });
        if let Some(host) = &self.host {
            input["host"] = json!(host);
        }
        input
    }

    pub fn key(&self) -> String {
        format!(
            "{}:{}#{}",
            self.host.as_deref().unwrap_or_default(),
            self.repository,
            self.number
        )
    }
}

/// The thread's linked pull requests, without those dismissed with their stack.
pub fn links(thread: &ThreadShell) -> impl Iterator<Item = &Value> {
    thread
        .extra
        .get("pullRequests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|link| link["source"].as_str() != Some("stack-dismissed"))
}

/// `resolveThreadCurrentPullRequestLink`: the newest open link, else the last updated one.
pub fn current_link(thread: &ThreadShell) -> Option<&Value> {
    let text = |link: &Value, name: &str| link[name].as_str().unwrap_or_default().to_owned();
    links(thread)
        .filter(|link| matches!(link["snapshot"]["state"].as_str(), None | Some("open")))
        .max_by_key(|link| text(link, "linkedAt"))
        .or_else(|| links(thread).max_by_key(|link| text(&link["snapshot"], "updatedAt")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Summary,
    Guide,
    Timeline,
    Code,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::Summary => crate::i18n::meaning(0x3cd3_193f_5c54_5013, "Summary"),
            Tab::Guide => t("Guide"),
            Tab::Timeline => t("Timeline"),
            Tab::Code => t("Code"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    Actions,
    Checkout,
    CommentFilter,
    Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerMode {
    Comment,
    Review,
}

pub enum PrDetailEvent {
    Close,
    ToggleMaximized,
}

pub struct PrDetail {
    session: Entity<Session>,
    pub reference: PrRef,
    /// The thread the panel was opened from (a badge or a thread link), for watch and link.
    thread_id: Option<String>,
    checking_out: bool,
    /// The list row, standing in until the detail answers (`listEntry`).
    seed: Option<Value>,
    detail: Option<Value>,
    runs_about: Entity<crate::workflows::RunsAbout>,
    activity: Option<Value>,
    detail_error: Option<String>,
    activity_error: Option<String>,
    linked_threads: usize,
    guide: Option<Value>,
    guide_error: Option<String>,
    guides_enabled: bool,
    pub tab: Tab,
    pub maximized: bool,
    /// Shown as a thread's right panel tab, under the panel's own tab strip.
    pub embedded: bool,
    /// The header folded to one row (`condensedByTab`), from the active tab's scroll.
    condensed: bool,
    /// The comment whose reaction picker is open.
    reacting: Option<String>,
    /// The review thread being resolved or reopened.
    resolving: Option<String>,
    guide_running: bool,
    description_open: bool,
    checks_open: bool,
    comments_open: bool,
    show_bots: bool,
    show_resolved: bool,
    newest_first: bool,
    timeline_newest: bool,
    /// Conversations opened by hand (a resolved thread or a collapsed group).
    expanded: std::collections::HashSet<String>,
    menu: Option<Menu>,
    over_trigger: bool,
    /// `useInlineActionConfirm`: the action whose second click confirms.
    armed: Option<&'static str>,
    /// Which code of the header reads "Copied", and what ends that.
    copied: Option<(&'static str, Task<()>)>,
    pending: Option<&'static str>,
    merge_method: Option<String>,
    composer_open: bool,
    composer_mode: ComposerMode,
    verdict: &'static str,
    comment: Entity<TextareaState>,
    review: Entity<TextareaState>,
    /// Dictation into the two.
    voices: [Field; 2],
    sending: bool,
    picker: Option<Entity<InputState>>,
    code: Option<Entity<crate::diff::DiffPanel>>,
    summary_scroll: ScrollHandle,
    timeline_scroll: ScrollHandle,
    guide_scroll: ScrollHandle,
    tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PrDetailEvent> for PrDetail {}

impl PrDetail {
    /// `pullRequestPanelContext(...) === "thread"`: shown in the panel of a thread of the same
    /// project that links this pull request.
    pub(crate) fn in_thread_context(&self, cx: &App) -> bool {
        if !self.embedded {
            return false;
        }
        let session = self.session.read(cx);
        let Some(thread) = self
            .thread_id
            .as_ref()
            .and_then(|id| session.shell.threads.get(id))
        else {
            return false;
        };
        if thread.project_id != self.reference.project_id {
            return false;
        }
        let repository = self.reference.repository.to_lowercase();
        thread
            .extra
            .get("pullRequests")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|link| link["source"].as_str() != Some("stack-dismissed"))
            .any(|link| {
                link["number"].as_u64() == Some(self.reference.number)
                    && link["repository"]
                        .as_str()
                        .is_some_and(|linked| linked.to_lowercase() == repository)
            })
    }

    /// Shown beside a thread, whose composer takes the tasks (`composerDraftTarget`).
    fn beside_thread(&self) -> bool {
        self.embedded && self.thread_id.is_some()
    }

    fn may_resolve(&self, cx: &App) -> bool {
        let locks = &self.machine(cx).grants;
        self.beside_thread()
            || !locks.deny("source-control:write") && !locks.deny("orchestration:operate")
    }

    /// `startCheckout`, `startHandoff`.
    fn check_out(&self, why: Why, task: Option<String>, cx: &mut Context<Self>) {
        if let Some(detail) = &self.detail {
            self.session.update(cx, |session, cx| {
                session.check_out_pull(detail, why, task, cx);
            });
        }
    }

    /// `startResolveConflicts`.
    fn resolve_conflicts(&self, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else {
            return;
        };
        let here = self.beside_thread();
        let task = crate::thread_details::pull_requests::resolve_prompt(detail, here);
        if here {
            self.session
                .update(cx, |session, cx| session.compose_task(task, cx));
        } else {
            self.check_out(Why::Conflicts, Some(task), cx);
        }
    }

    /// Whether the detail has answered (a tab shows its state glyph from then on).
    pub fn is_read(&self) -> bool {
        self.detail.is_some()
    }

    pub fn new(
        session: Entity<Session>,
        reference: PrRef,
        seed: Option<Value>,
        thread_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let comment = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 9));
        let review = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 9));
        let subscriptions = vec![
            cx.observe(&session, |this, session, cx| {
                let checkout = session.read(cx).pull_checkout.is_some();
                if std::mem::replace(&mut this.checking_out, checkout) != checkout {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&comment, window, Self::typed),
            cx.subscribe_in(&review, window, Self::typed),
        ];
        let voices = [comment.clone(), review.clone()].map(|input| Field::new(input, cx));
        let guides_enabled = (session.read(cx))
            .machine_of_project(&reference.project_id)
            .server_settings["reviewGuidesEnabled"]
            .as_bool()
            .unwrap_or(false);
        let mut this = Self {
            runs_about: cx.new(|_| crate::workflows::RunsAbout::new(session.clone())),
            session,
            reference,
            thread_id,
            seed,
            detail: None,
            activity: None,
            detail_error: None,
            activity_error: None,
            linked_threads: 0,
            guide: None,
            guide_error: None,
            guides_enabled,
            tab: Tab::Summary,
            maximized: false,
            embedded: false,
            checking_out: false,
            condensed: false,
            reacting: None,
            resolving: None,
            guide_running: false,
            description_open: true,
            checks_open: false,
            comments_open: true,
            show_bots: false,
            show_resolved: false,
            newest_first: true,
            timeline_newest: true,
            expanded: Default::default(),
            menu: None,
            over_trigger: false,
            armed: None,
            copied: None,
            pending: None,
            merge_method: None,
            composer_open: false,
            composer_mode: ComposerMode::Comment,
            verdict: "comment",
            comment,
            review,
            voices,
            sending: false,
            picker: None,
            code: None,
            summary_scroll: ScrollHandle::new(),
            timeline_scroll: ScrollHandle::new(),
            guide_scroll: ScrollHandle::new(),
            tasks: Vec::new(),
            _subscriptions: subscriptions,
        };
        this.load(false, cx);
        this
    }

    /// The machine its project is on.
    fn machine<'a>(&self, cx: &'a App) -> &'a Machine {
        (self.session.read(cx)).machine_of_project(&self.reference.project_id)
    }

    fn client(&self, cx: &App) -> Option<PullClient> {
        let session = self.session.read(cx);
        session.pull_client(self.machine(cx).key)
    }

    /// `pullRequests.detail`, `.activity` and `.linkedThreads` (and `.reviewGuide` with guides on).
    pub fn load(&mut self, refresh: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client(cx) else {
            return;
        };
        let reference = self.reference.input();
        let mut detail_input = reference.clone();
        detail_input["allowStale"] = json!(false);
        let guides = self.guides_enabled;
        let request = bridge::spawn(async move {
            if refresh {
                let _ = client
                    .call("pullRequests.invalidate", json!({ "reference": reference }))
                    .await;
            }
            let detail = client.call("pullRequests.detail", detail_input).await;
            let activity = client
                .call("pullRequests.activity", reference.clone())
                .await;
            let threads = client
                .call("pullRequests.linkedThreads", reference.clone())
                .await;
            let guide = if guides {
                Some(client.call("pullRequests.reviewGuide", reference).await)
            } else {
                None
            };
            (detail, activity, threads, guide)
        });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                if let Some((mut detail, mut activity, threads, guide)) = result {
                    // `usePullRequestDetail`: the activity's author and reviewers win, since
                    // hosts drop reviewed actors from the requests the detail lists.
                    if let Ok(detail) = detail.as_mut() {
                        let url = (detail["provider"].as_str() == Some("github"))
                            .then(|| detail["url"].as_str().map(str::to_owned))
                            .flatten();
                        if let Some(url) = url {
                            logic::autolink_bodies(detail, &url);
                            if let Ok(activity) = activity.as_mut() {
                                logic::autolink_bodies(activity, &url);
                            }
                        }
                        if let Ok(activity) = activity.as_ref() {
                            for key in ["author", "reviewers"] {
                                if !activity[key].is_null() {
                                    detail[key] = activity[key].clone();
                                }
                            }
                        }
                    }
                    match detail {
                        Ok(mut detail) => {
                            this.session
                                .update(cx, |session, cx| session.observe_pr(&detail, cx));
                            let server = this.machine(cx).key;
                            let about = json!({
                                "subject": detail["url"],
                                "pullRequest": this.reference.input(),
                            });
                            this.runs_about
                                .update(cx, |runs, cx| runs.show(server, about, cx));
                            if this.machine(cx).grants.deny("source-control:write") {
                                logic::lock_writes(&mut detail);
                            }
                            this.detail = Some(detail);
                            this.detail_error = None;
                        }
                        Err(error) => this.detail_error = Some(error.to_string()),
                    }
                    match activity {
                        Ok(activity) => {
                            this.activity = Some(activity);
                            this.activity_error = None;
                        }
                        Err(error) => this.activity_error = Some(error.to_string()),
                    }
                    this.linked_threads = threads
                        .ok()
                        .and_then(|value| value["threads"].as_array().map(Vec::len))
                        .unwrap_or(0);
                    match guide {
                        Some(Ok(guide)) => {
                            this.guide = Some(guide);
                            this.guide_error = None;
                        }
                        Some(Err(error)) => this.guide_error = Some(error.to_string()),
                        None => {}
                    }
                } else {
                    this.detail_error = Some("The server did not answer.".into());
                }
                this.tasks.retain(|task| !task.is_ready());
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// What the header shows: the detail, or the list row until it answers.
    pub fn url(&self) -> Option<&str> {
        self.shown()?["url"].as_str().filter(|url| !url.is_empty())
    }

    fn shown(&self) -> Option<&Value> {
        self.detail.as_ref().or(self.seed.as_ref())
    }

    fn can(&self, action: &str) -> bool {
        self.detail
            .as_ref()
            .is_some_and(|detail| logic::can(detail, action))
    }

    fn merge_methods(&self) -> Vec<String> {
        self.detail
            .as_ref()
            .map(logic::merge_methods)
            .unwrap_or_default()
    }

    fn selected_merge_method(&self, cx: &Context<Self>) -> Option<String> {
        let detail = self.detail.as_ref()?;
        let preferred = &self.machine(cx).server_settings["pullRequestMergeMethod"];
        logic::merge_method(detail, self.merge_method.as_deref(), preferred.as_str())
    }

    /// `pullRequests.runAction`, then a fresh read.
    fn perform(&mut self, action: &'static str, cx: &mut Context<Self>) {
        self.menu = None;
        self.armed = None;
        let Some(client) = self.client(cx) else {
            return;
        };
        let mut input = self.reference.input();
        input["action"] = json!(action);
        if action == "merge" {
            if let Some(method) = self.selected_merge_method(cx) {
                input["mergeMethod"] = json!(method);
            }
            if let Some(sha) = self.detail.as_ref().and_then(|d| d["headSha"].as_str()) {
                input["expectedHeadSha"] = json!(sha);
            }
        }
        self.pending = Some(action);
        let request =
            bridge::spawn(async move { client.call("pullRequests.runAction", input).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = None;
                match result {
                    Some(Ok(_)) => this.load(true, cx),
                    Some(Err(error)) => toast_error(action_failure(action), error.to_string(), cx),
                    None => toast_error(action_failure(action), String::new(), cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// A destructive or merging action asks for a second click (`useInlineActionConfirm`).
    fn confirm_or_arm(&mut self, action: &'static str, cx: &mut Context<Self>) {
        if self.armed == Some(action) {
            self.perform(action, cx);
        } else {
            self.armed = Some(action);
            cx.notify();
        }
    }

    fn typed(
        &mut self,
        _: &Entity<TextareaState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter {
                secondary: true,
                shift: false,
            } => self.send(false, window, cx),
            _ => {}
        }
    }

    /// Dictation into the field that shows.
    fn voice(&self) -> &Field {
        &self.voices[usize::from(self.composer_mode == ComposerMode::Review)]
    }

    fn follow_dictation(&mut self, cx: &mut Context<Self>) {
        let shows = self.composer_open.then_some(self.composer_mode);
        let server = self.machine(cx).key;
        let reference = &self.reference;
        let target = |mode, name: &str| {
            (shows == Some(mode)).then(|| Target {
                owner: format!("{name}:{server}:{}", reference.input()).into(),
                server,
                project: Some(reference.project_id.clone()),
            })
        };
        let [comment, review] = [
            target(ComposerMode::Comment, "pr-comment"),
            target(ComposerMode::Review, "pr-review"),
        ];
        self.voices[0].follow(comment, cx);
        self.voices[1].follow(review, cx);
    }

    /// `pullRequests.comment` (or a review with `submitReview`) from the composer, with what is
    /// still being said.
    fn send(&mut self, close: bool, window: &mut Window, cx: &mut Context<Self>) {
        let review = self.composer_mode == ComposerMode::Review;
        if self
            .voice()
            .submit_after(window, cx, move |this, window, cx| {
                this.send(close, window, cx);
            })
        {
            return;
        }
        let field = if review { &self.review } else { &self.comment };
        let body = field.read(cx).value().trim().to_owned();
        if self.sending || (!review && body.is_empty()) {
            return;
        }
        let Some(client) = self.client(cx) else {
            return;
        };
        let mut input = self.reference.input();
        input["body"] = json!(body);
        let method = if review {
            input["verdict"] = json!(self.verdict);
            input["comments"] = json!([]);
            if let Some(sha) = self.detail.as_ref().and_then(|d| d["headSha"].as_str()) {
                input["expectedHeadSha"] = json!(sha);
            }
            "pullRequests.submitReview"
        } else {
            "pullRequests.comment"
        };
        let close_input = close.then(|| {
            let mut input = self.reference.input();
            input["action"] = json!(if self.state() == "open" {
                "close"
            } else {
                "reopen"
            });
            input
        });
        self.sending = true;
        let request = bridge::spawn(async move {
            let sent = client.call(method, input).await;
            if sent.is_ok()
                && let Some(close) = close_input
            {
                client
                    .call("pullRequests.runAction", close)
                    .await
                    .map(|_| Value::Null)
            } else {
                sent
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sending = false;
                match result {
                    Some(Ok(_)) => {
                        let field = if review { &this.review } else { &this.comment };
                        field.update(cx, |input, cx| input.set_value("", window, cx));
                        this.composer_open = false;
                        this.load(true, cx);
                    }
                    Some(Err(error)) => toast_error(
                        if review {
                            "Could not submit the review"
                        } else {
                            t("Could not post the comment")
                        },
                        error.to_string(),
                        cx,
                    ),
                    None => toast_error(t("Could not post the comment"), String::new(), cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// `PullRequestApproveAction`: an approving review with no body.
    fn approve(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client(cx) else {
            return;
        };
        let mut input = self.reference.input();
        input["verdict"] = json!("approve");
        input["body"] = json!("");
        input["comments"] = json!([]);
        if let Some(sha) = self.detail.as_ref().and_then(|d| d["headSha"].as_str()) {
            input["expectedHeadSha"] = json!(sha);
        }
        self.pending = Some("approve");
        let request =
            bridge::spawn(async move { client.call("pullRequests.submitReview", input).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = None;
                match result {
                    Some(Ok(_)) => this.load(true, cx),
                    Some(Err(error)) => toast_error("Could not approve", error.to_string(), cx),
                    None => toast_error("Could not approve", String::new(), cx),
                }
            });
        }));
        cx.notify();
    }

    fn state(&self) -> &str {
        self.shown()
            .and_then(|d| d["state"].as_str())
            .unwrap_or("open")
    }

    fn copy(&mut self, text: String, cx: &mut Context<Self>) {
        self.menu = None;
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
        cx.notify();
    }

    /// `PullRequestCopyableCode`: the code reads "Copied" for a moment.
    fn copy_code(&mut self, id: &'static str, code: String, cx: &mut Context<Self>) {
        self.copy(code, cx);
        let end = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1600))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.copied = None;
                cx.notify();
            });
        });
        self.copied = Some((id, end));
    }

    /// `pullRequest.copyNumber`.
    pub fn copy_number(&mut self, cx: &mut Context<Self>) {
        let number = format!("#{}", self.reference.number);
        self.copy(number, cx);
    }

    fn open_url(&mut self, url: &str, cx: &mut Context<Self>) {
        self.menu = None;
        cx.open_url(url);
        cx.notify();
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        let input = cx
            .new(|cx| InputState::new(window, cx).placeholder(t("Search threads or projects...")));
        let handle = gpui_kit::Focusable::focus_handle(input.read(cx), cx);
        window.focus(&handle, cx);
        cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        self.picker = Some(input);
        cx.notify();
    }

    fn thread_key(&self) -> Value {
        json!({
            "host": self.reference.host.clone().unwrap_or_else(|| "github.com".into()),
            "repository": self.reference.repository,
            "number": self.reference.number,
        })
    }

    /// `thread.pull-request.link` (`source: "manual"`) from the picker.
    fn link_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let Some(url) = self
            .shown()
            .and_then(|d| d["url"].as_str())
            .map(str::to_owned)
        else {
            return;
        };
        let mut command = self.thread_key();
        command["type"] = json!("thread.pull-request.link");
        command["commandId"] = json!(crate::issues::uuid_v4());
        command["threadId"] = json!(thread_id);
        command["url"] = json!(url);
        command["source"] = json!("manual");
        self.picker = None;
        self.dispatch(command, t("Could not link the pull request"), cx);
    }

    fn dispatch(&mut self, command: Value, failure: &'static str, cx: &mut Context<Self>) {
        let Some(client) = self.client(cx) else {
            return;
        };
        let request =
            bridge::spawn(
                async move { client.call("orchestration.dispatchCommand", command).await },
            );
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(_)) => this.load(false, cx),
                Some(Err(error)) => toast_error(failure, error.to_string(), cx),
                None => toast_error(failure, String::new(), cx),
            });
        }));
        cx.notify();
    }

    /// The thread's link to this pull request (`ThreadPullRequestLink`), when opened from one.
    fn thread_link(&self, cx: &Context<Self>) -> Option<Value> {
        let thread_id = self.thread_id.as_deref()?;
        let session = self.session.read(cx);
        let thread = session.shell.threads.get(thread_id)?;
        self.link_in(thread).cloned()
    }

    fn link_in<'a>(&self, thread: &'a ThreadShell) -> Option<&'a Value> {
        let mut links = thread.extra.get("pullRequests")?.as_array()?.iter();
        links.find(|link| {
            link["number"].as_u64() == Some(self.reference.number)
                && link["repository"].as_str() == Some(self.reference.repository.as_str())
        })
    }

    /// `thread.pull-request.watch`: Watch for changes / Stop watching.
    fn set_watching(&mut self, watching: bool, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(thread_id) = self.thread_id.clone() else {
            return;
        };
        let mut command = self.thread_key();
        command["type"] = json!("thread.pull-request.watch");
        command["commandId"] = json!(crate::issues::uuid_v4());
        command["threadId"] = json!(thread_id);
        command["watching"] = json!(watching);
        self.dispatch(
            command,
            if watching {
                "Could not watch the pull request"
            } else {
                "Could not stop watching"
            },
            cx,
        );
    }

    /// `pullRequests.setReaction` on a comment (or the pull request with no subject).
    fn set_reaction(
        &mut self,
        subject: Option<String>,
        content: &'static str,
        reacted: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client(cx) else {
            return;
        };
        let mut input = self.reference.input();
        if let Some(subject) = subject {
            input["subjectId"] = json!(subject);
        }
        input["content"] = json!(content);
        input["reacted"] = json!(reacted);
        let request =
            bridge::spawn(async move { client.call("pullRequests.setReaction", input).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            // `ReactionBar` reports a failure without the reason.
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(_)) => this.load(false, cx),
                _ => toast_error(t("The reaction could not be saved"), String::new(), cx),
            });
        }));
    }

    /// `pullRequests.setThreadResolution` (`PullRequestResolveThreadButton`).
    fn set_resolution(&mut self, thread_id: String, resolved: bool, cx: &mut Context<Self>) {
        let Some(client) = self.client(cx) else {
            return;
        };
        if self.resolving.is_some() {
            return;
        }
        let mut input = self.reference.input();
        input["threadId"] = json!(thread_id);
        input["resolved"] = json!(resolved);
        self.resolving = Some(thread_id);
        let request =
            bridge::spawn(
                async move { client.call("pullRequests.setThreadResolution", input).await },
            );
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.resolving = None;
                let failure = if resolved {
                    "Could not resolve the conversation"
                } else {
                    "Could not reopen the conversation"
                };
                match result {
                    Some(Ok(_)) => this.load(false, cx),
                    Some(Err(error)) => toast_error(failure, error.to_string(), cx),
                    None => toast_error(failure, String::new(), cx),
                }
            });
        }));
        cx.notify();
    }

    /// `pullRequests.generateReviewGuide`, then the stored guide re-read.
    fn write_guide(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(client) = self.client(cx) else {
            return;
        };
        if self.guide_running {
            return;
        }
        self.guide_running = true;
        self.guide_error = None;
        let input = self.reference.input();
        let request =
            bridge::spawn(
                async move { client.call("pullRequests.generateReviewGuide", input).await },
            );
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.guide_running = false;
                match result {
                    Some(Ok(_)) => this.load(false, cx),
                    Some(Err(error)) => this.guide_error = Some(error.to_string()),
                    None => this.guide_error = Some("The server did not answer.".into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = (self.menu != Some(menu)).then_some(menu);
        self.armed = None;
        cx.notify();
    }

    pub fn select_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        self.condensed = false;
        if tab == Tab::Code && self.code.is_none() {
            let session = self.session.clone();
            let reference = self.reference.input();
            self.code = Some(cx.new(|cx| {
                let mut panel = crate::diff::DiffPanel::new(session, window, cx);
                panel.show_pull_request(reference, cx);
                panel
            }));
        }
        cx.notify();
    }

    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn automation(
        &mut self,
        verb: &str,
        rest: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match verb {
            "tab" => {
                let tab = match rest {
                    "timeline" => Tab::Timeline,
                    "code" => Tab::Code,
                    "guide" => Tab::Guide,
                    _ => Tab::Summary,
                };
                self.select_tab(tab, window, cx);
            }
            "menu" => {
                let menu = match rest {
                    "checkout" => Menu::Checkout,
                    "filter" => Menu::CommentFilter,
                    "verdict" => Menu::Verdict,
                    _ => Menu::Actions,
                };
                self.toggle_menu(menu, cx);
            }
            "checks" => {
                self.checks_open = !self.checks_open;
                cx.notify();
            }
            "composer" => {
                self.composer_open = !self.composer_open;
                if rest == "review" {
                    self.composer_mode = ComposerMode::Review;
                }
                if self.composer_open {
                    let field = if self.composer_mode == ComposerMode::Review {
                        &self.review
                    } else {
                        &self.comment
                    };
                    let handle = gpui_kit::Focusable::focus_handle(field.read(cx), cx);
                    window.focus(&handle, cx);
                }
                cx.notify();
            }
            "comment" => {
                self.comment.update(cx, |input, cx| {
                    input.set_value(rest.to_owned(), window, cx);
                });
                cx.notify();
            }
            "send" => self.send(false, window, cx),
            "action" => {
                let action = match rest {
                    "merge" => "merge",
                    "close" => "close",
                    "reopen" => "reopen",
                    "ready" => "ready",
                    _ => "draft",
                };
                self.perform(action, cx);
            }
            "approve" => self.approve(cx),
            "guide" => self.write_guide(cx),
            "react" => {
                self.reacting = (!rest.is_empty()).then(|| rest.to_owned());
                cx.notify();
            }
            "filters" => {
                self.show_resolved = rest.contains("resolved");
                self.show_bots = rest.contains("bots");
                cx.notify();
            }
            "link" => self.open_picker(window, cx),
            "watch" => self.set_watching(rest != "off", cx),
            "scroll" => {
                let handle = match self.tab {
                    Tab::Timeline => &self.timeline_scroll,
                    Tab::Guide => &self.guide_scroll,
                    _ => &self.summary_scroll,
                };
                let y: f32 = rest.parse().unwrap_or(0.);
                handle.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-y)));
                cx.notify();
            }
            "refresh" => self.load(true, cx),
            _ => {}
        }
    }
}

pub fn action_failure(action: &str) -> &'static str {
    match action {
        "merge" => t("Could not merge this pull request"),
        "close" => t("Could not close this pull request"),
        "reopen" => t("Could not reopen this pull request"),
        "ready" => t("Could not mark this ready for review"),
        "draft" => t("Could not convert this to a draft"),
        _ => "Could not update this pull request",
    }
}

pub fn toast_error<T: 'static>(title: &str, detail: String, cx: &mut Context<T>) {
    let mut toast = crate::toast::Toast::new(crate::toast::Kind::Error, title.to_owned());
    if !detail.is_empty() {
        toast = toast.description(detail);
    }
    crate::toast::show(toast, cx);
    cx.notify();
}
