//! The draft's context strip under the composer (`BranchToolbar.tsx`,
//! `BranchToolbarBranchSelector.tsx`, `BranchPicker.tsx`): where the thread runs (the current
//! checkout or a new worktree), the ref picker, and the permission mode.

mod run_on;

use std::future::Future;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable as _, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window,
    deferred, div, px,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::t3_protocol::commands::WorkspaceStrategy;
use t3_client::t3_protocol::common::{ModelSelection, ThreadId};
use t3_client::t3_protocol::serde_util::Extra;
use t3_client::t3_protocol::shell::ServerKey;

use crate::bridge::{self, Pump};
use crate::composer::Composer;
use crate::i18n::t;
use crate::permissions::{Closed, PermissionsMenu};
use crate::prefs::dp;
use crate::session::picks::Workspace;
use crate::session::{Selection, Session};
use crate::theme::{Theme, radius};
use crate::ui::{icon, middle_truncate, popup, theme};

/// `VCS_REF_LIST_LIMIT`.
const REF_PAGE: u64 = 100;

/// A `vcs.listRefs` row.
#[derive(Clone, Debug, PartialEq)]
struct VcsRef {
    name: String,
    is_remote: bool,
    current: bool,
    is_default: bool,
    worktree_path: Option<String>,
}

impl VcsRef {
    fn parse(value: &Value) -> Option<Self> {
        Some(Self {
            name: value["name"].as_str()?.to_owned(),
            is_remote: value["isRemote"].as_bool() == Some(true),
            current: value["current"].as_bool() == Some(true),
            is_default: value["isDefault"].as_bool() == Some(true),
            worktree_path: value["worktreePath"].as_str().map(str::to_owned),
        })
    }
}

/// Where a picked ref is checked out, and the worktree the thread then runs in.
struct Target {
    cwd: Option<String>,
    worktree: Option<String>,
    /// Another worktree already has the ref.
    reuses: bool,
}

/// One picker row: a listed ref or "Create new ref".
#[derive(Clone, Debug, PartialEq)]
enum Item {
    Ref(VcsRef),
    Create(String),
}

/// `sanitizeNewRefName`: Git rejects ASCII whitespace in ref names.
fn sanitize_new_ref_name(raw: &str) -> String {
    raw.trim_matches(|c: char| c.is_ascii_whitespace())
        .split(|c: char| c.is_ascii_whitespace())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// `refSearchMatches` (case-folded substring).
fn ref_matches(name: &str, query: &str) -> bool {
    let fold = |value: &str| value.to_lowercase().replace('ς', "σ");
    fold(name).contains(&fold(query))
}

/// `shouldIncludeBranchPickerItem`.
fn include_item(name: &str, query: &str) -> bool {
    if query.is_empty() || ref_matches(name, query) {
        return true;
    }
    let sanitized = sanitize_new_ref_name(query);
    !sanitized.is_empty() && sanitized != query && ref_matches(name, &sanitized)
}

/// `resolveBranchTriggerLabel`.
fn branch_trigger_label(
    branch: Option<&str>,
    new_worktree: bool,
    start_from_origin: bool,
    is_remote: Option<bool>,
) -> String {
    match branch {
        None => t("Select ref").into(),
        Some(branch) if new_worktree => {
            if start_from_origin && is_remote == Some(false) {
                tr!("From {branch} (remote)", branch)
            } else {
                tr!("From {branch}", branch)
            }
        }
        Some(branch) => branch.to_owned(),
    }
}

/// The badge after a ref's name (`BranchPickerRefItem`).
fn ref_badge(entry: &VcsRef, project_cwd: Option<&str>) -> Option<&'static str> {
    let secondary_worktree = entry
        .worktree_path
        .as_deref()
        .is_some_and(|path| Some(path) != project_cwd);
    if entry.current {
        Some("current")
    } else if secondary_worktree {
        Some("worktree")
    } else if entry.is_remote {
        Some("remote")
    } else if entry.is_default {
        Some("default")
    } else {
        None
    }
}

#[derive(Default)]
struct RefList {
    refs: Vec<VcsRef>,
    total: u64,
    /// `nextCursor`: where the next page starts, `None` on the last page.
    cursor: Option<Value>,
    loading: bool,
    loading_more: bool,
    loaded: bool,
}

/// `vcs.status` as `subscribeVcsStatus` reports it, its local and remote halves kept apart
/// (`applyGitStatusStreamEvent`).
#[derive(Default)]
pub struct VcsStatus {
    pub local: Option<Value>,
    pub remote: Option<Value>,
}

impl VcsStatus {
    pub fn apply(&mut self, event: &Value) {
        match event["_tag"].as_str() {
            Some("snapshot") => {
                self.local = Some(event["local"].clone());
                self.remote = Some(event["remote"].clone());
            }
            Some("localUpdated") => self.local = Some(event["local"].clone()),
            Some("remoteUpdated") => self.remote = Some(event["remote"].clone()),
            _ => {}
        }
    }

    /// `refName` when the folder is a repository; the inner `None` is a detached HEAD.
    fn branch(&self) -> Option<Option<String>> {
        let local = self.local.as_ref()?;
        let repo = local["isRepo"].as_bool() == Some(true);
        Some(
            local["refName"]
                .as_str()
                .filter(|_| repo)
                .map(str::to_owned),
        )
    }

    fn pr(&self) -> Option<&Value> {
        self.remote
            .as_ref()
            .map(|remote| &remote["pr"])
            .filter(|pr| pr.is_object())
    }
}

/// `@xl` on the composer surface: 36rem.
const XL_SURFACE: f32 = 576.;
/// A strip control around its label: border, `px-[7px]`, the 12px icon and the 6px gap.
const CONTROL_CHROME: f32 = 2. + 14. + 12. + 6.;

pub struct BranchToolbar {
    session: Entity<Session>,
    /// The machine the open thread or draft is on.
    server: ServerKey,
    run_on: run_on::RunOn,
    /// The strip's last laid-out width: `@xl/composer-surface` (36rem) pushes the branch right.
    strip_width: std::rc::Rc<std::cell::Cell<f32>>,
    /// The labels are hidden (`data-compact`), kept for the expand hysteresis.
    compact: bool,
    /// What the link badges on the strip say, whose width the labels must leave.
    badges: std::cell::RefCell<Vec<String>>,
    /// The project root the branch stream and ref list follow.
    cwd: Option<String>,
    /// The open thread, or `None` on a draft.
    thread: Option<ThreadId>,
    /// The thread, or the one the open draft becomes: another draft starts from the defaults.
    surface: Option<ThreadId>,
    /// `subscribeVcsStatus` on the checkout the thread runs in (`branchCwd`).
    pub status: VcsStatus,
    status_cwd: Option<String>,
    /// How far cloning the project was when `status_cwd` was asked about.
    status_clone: Option<String>,
    status_stream: Option<(Pump, Task<()>)>,
    /// The draft's own branch (`draftThread.branch`), set by a pick on the checkout; the branch's
    /// pull request shows only while it names the checked-out branch.
    picked: Option<String>,
    /// "New worktree" instead of the current checkout.
    new_worktree: bool,
    /// The open thread's worktree is still being made.
    preparing: bool,
    /// The worktree base (or, on the checkout, the branch an existing worktree holds).
    chosen: Option<String>,
    /// A ref checked out in another worktree was picked: the thread runs there.
    worktree_path: Option<String>,
    start_from_origin: bool,
    /// The user chose the checkout or a new worktree.
    explicit: bool,
    /// The branch a switch is moving to, shown until the stream reports it.
    switching: Option<String>,
    refs: RefList,
    refs_task: Option<Task<()>>,
    list_scroll: ScrollHandle,
    permissions: Entity<PermissionsMenu>,
    composer: WeakEntity<Composer>,
    /// The badge whose list is up, and the wait before that changes.
    tip: Option<Badge>,
    tip_task: Option<Task<()>>,
    menu_open: bool,
    menu_highlight: Option<usize>,
    menu_focus: FocusHandle,
    pub picker_open: bool,
    /// The open picker belongs to the thread details card, not to the strip.
    pub picker_in_card: bool,
    highlight: Option<usize>,
    search: Entity<InputState>,
    /// The pointer is over a trigger, so its click (not the outside-press) toggles the popup.
    pub over_trigger: bool,
    _subscriptions: Vec<Subscription>,
}

/// A linked issue picked from the badge's list.
pub struct OpenIssue(pub Value);

impl gpui_kit::EventEmitter<OpenIssue> for BranchToolbar {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Badge {
    PullRequest,
    Issue,
}

impl Badge {
    fn id(self) -> &'static str {
        match self {
            Self::PullRequest => "branch-pr-badge",
            Self::Issue => "branch-issue-badge",
        }
    }
}

impl BranchToolbar {
    pub fn new(
        session: Entity<Session>,
        composer: WeakEntity<Composer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search refs...")));
        let permissions = cx.new(|cx| PermissionsMenu::new(session.clone(), cx));
        let thread = session.read(cx).thread.clone();
        let subscriptions = vec![
            cx.observe(&permissions, |_, _, cx| cx.notify()),
            cx.subscribe_in(&permissions, window, |this, _, _: &Closed, window, cx| {
                let _ = this
                    .composer
                    .update(cx, |composer, cx| composer.focus(window, cx));
            }),
            cx.observe(&session, |this, _, cx| this.sync(cx)),
            cx.observe(&thread, |this, _, cx| this.follow_setup(cx)),
            cx.observe_global::<crate::settings::store::ClientSettings>(BranchToolbar::sync),
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.highlight = (!this.query(cx).is_empty()).then_some(0);
                    this.load_refs(cx);
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            server: session.read(cx).key,
            run_on: run_on::RunOn::default(),
            session,
            strip_width: std::rc::Rc::new(std::cell::Cell::new(f32::MAX)),
            compact: false,
            badges: std::cell::RefCell::default(),
            cwd: None,
            thread: None,
            surface: None,
            status: VcsStatus::default(),
            status_cwd: None,
            status_clone: None,
            status_stream: None,
            picked: None,
            new_worktree: false,
            preparing: false,
            chosen: None,
            worktree_path: None,
            start_from_origin: false,
            explicit: false,
            switching: None,
            refs: RefList::default(),
            refs_task: None,
            list_scroll: ScrollHandle::new(),
            permissions,
            composer,
            tip: None,
            tip_task: None,
            menu_open: false,
            menu_highlight: None,
            menu_focus: cx.focus_handle(),
            picker_open: false,
            picker_in_card: false,
            highlight: None,
            search,
            over_trigger: false,
            _subscriptions: subscriptions,
        };
        this.sync(cx);
        this
    }

    /// Follows the open draft or thread: another one resets the strip and resubscribes.
    fn sync(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, Session::follow_balance);
        let session = self.session.read(cx);
        let connected = session.client().is_some();
        let (cwd, thread) = match &session.selection {
            Selection::Draft { project, .. } if connected => (session.project_root(project), None),
            Selection::Thread(id) if connected => match session.shell.threads.get(id) {
                Some(thread) => (session.project_root(&thread.project_id), Some(id.clone())),
                None => (None, None),
            },
            _ => (None, None),
        };
        let surface = session.surface_thread_id();
        let server = session.key;
        if server == self.server
            && cwd == self.cwd
            && thread == self.thread
            && surface == self.surface
        {
            self.follow_picks(cx);
            self.follow_thread(cx);
            return;
        }
        let picks = self.picked_workspace(cx).unwrap_or_default();
        self.server = server;
        self.cwd = cwd;
        self.thread = thread;
        self.surface = surface;
        self.status = VcsStatus::default();
        self.status_cwd = None;
        self.status_stream = None;
        self.adopt(if self.thread.is_none() {
            picks
        } else {
            Workspace::default()
        });
        self.preparing = false;
        self.switching = None;
        self.refs = RefList::default();
        self.refs_task = None;
        self.run_on.close();
        self.close_menus(cx);
        if self.new_worktree {
            self.load_refs(cx);
        }
        self.follow_thread(cx);
        self.follow_status(cx);
        self.publish(cx);
        cx.notify();
    }

    /// `resolveEffectiveEnvMode`: a thread is in its new worktree while that is still being made.
    fn follow_setup(&mut self, cx: &mut Context<Self>) {
        let preparing = self.thread.is_some() && self.worktree_path.is_none() && {
            let model = self.session.read(cx).thread.read(cx);
            model.thread_id == self.thread && model.prepares_worktree()
        };
        if self.preparing != preparing {
            self.preparing = preparing;
            self.new_worktree = preparing;
            self.start_from_origin = false;
            self.follow_status(cx);
            self.publish(cx);
            cx.notify();
        }
    }

    /// A thread keeps its own branch and worktree on the server.
    fn follow_thread(&mut self, cx: &mut Context<Self>) {
        let Some(id) = &self.thread else {
            return;
        };
        let Some(thread) = self.session.read(cx).shell.threads.get(id) else {
            return;
        };
        let worktree = thread.worktree_path.clone().filter(|path| !path.is_empty());
        if self.chosen != thread.branch || self.worktree_path != worktree {
            self.chosen = thread.branch.clone();
            self.picked = self.chosen.clone();
            self.worktree_path = worktree;
            self.follow_status(cx);
            cx.notify();
        }
        self.follow_setup(cx);
    }

    /// `branchCwd`: the worktree the thread runs in, else the project root.
    fn branch_cwd(&self) -> Option<String> {
        if self.new_worktree {
            return self.cwd.clone();
        }
        self.worktree_path.clone().or_else(|| self.cwd.clone())
    }

    /// (Re)subscribes `subscribeVcsStatus` when the checkout changes; omitting the working
    /// tree's files as the branch selector does.
    fn follow_status(&mut self, cx: &mut Context<Self>) {
        let cwd = self.branch_cwd();
        let clone = self.session.read(cx).open_clone();
        let clone = clone.and_then(|clone| clone["phase"].as_str().map(str::to_owned));
        if cwd == self.status_cwd && clone == self.status_clone && self.status_stream.is_some() {
            return;
        }
        self.status_clone = clone;
        self.status_cwd = cwd.clone();
        self.status = VcsStatus::default();
        self.status_stream = None;
        let (Some(cwd), Some(client)) = (cwd, self.session.read(cx).client().cloned()) else {
            return;
        };
        let input = json!({ "cwd": cwd, "omitWorkingTreeFiles": true });
        let Ok(subscription) = client.stream::<Value>("subscribeVcsStatus", input) else {
            return;
        };
        let (pump, mut rx) = bridge::pump(subscription);
        let task = cx.spawn(async move |this, cx| {
            while let Some(batch) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    for event in batch {
                        if let Ok(StreamEvent::Item(event)) = event {
                            this.status.apply(&event);
                            if this.switching.is_some() && this.switching == this.current() {
                                this.switching = None;
                            }
                        }
                    }
                    this.publish(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        self.status_stream = Some((pump, task));
    }

    fn current(&self) -> Option<String> {
        self.status.branch().flatten()
    }

    /// `resolveLocalCheckoutBranchMismatch`: the branch the open thread last ran on, the one the
    /// project's checkout is on now, and that checkout.
    pub fn mismatch(&self) -> Option<(&ThreadId, String, String, String)> {
        let thread = self.thread.as_ref()?;
        if self.new_worktree || self.worktree_path.is_some() || self.switching.is_some() {
            return None;
        }
        let ran_on = self.picked.clone().filter(|branch| !branch.is_empty())?;
        let current = self.current().filter(|branch| *branch != ran_on)?;
        Some((thread, ran_on, current, self.cwd.clone()?))
    }

    /// The draft's branch (`activeThreadBranch`): the worktree base, the existing worktree's
    /// branch, or what a pick on the checkout set.
    fn thread_branch(&self) -> Option<String> {
        if self.new_worktree {
            let base = || self.default_base().filter(|_| !self.preparing);
            return self.chosen.clone().or_else(base);
        }
        if self.worktree_path.is_some() {
            return self.chosen.clone();
        }
        // A draft follows its checkout (`resolveLiveThreadBranchUpdate`).
        if self.thread.is_none() {
            return self.current();
        }
        self.picked.clone()
    }

    /// `resolveDisplayedThreadPr`: the checkout's open pull request, while the thread's branch is
    /// the one shown and the one checked out.
    pub fn displayed_pr(&self) -> Option<&Value> {
        let branch = self.thread_branch()?;
        if self.active_branch().as_deref() != Some(branch.as_str())
            || self.current().as_deref() != Some(branch.as_str())
        {
            return None;
        }
        self.status
            .pr()
            .filter(|pr| pr["state"].as_str() == Some("open"))
    }

    fn query(&self, cx: &App) -> String {
        self.search
            .read(cx)
            .value()
            .trim_matches(|c: char| c.is_ascii_whitespace())
            .to_owned()
    }

    /// `resolveDefaultWorktreeBaseBranch`.
    fn default_base(&self) -> Option<String> {
        let refs = &self.refs.refs;
        refs.iter()
            .find(|entry| entry.is_default)
            .or_else(|| refs.iter().find(|entry| entry.current))
            .map(|entry| entry.name.clone())
    }

    fn picked_workspace(&self, cx: &App) -> Option<Workspace> {
        self.session.read(cx).picks(cx)?.workspace.clone()
    }

    fn adopt(&mut self, workspace: Workspace) {
        self.new_worktree = workspace.new_worktree;
        self.start_from_origin = workspace.start_from_origin;
        self.explicit = workspace.explicit;
        self.picked = workspace.picked;
        self.chosen = workspace.chosen;
        self.worktree_path = workspace.worktree_path;
    }

    fn own_workspace(&self) -> Workspace {
        Workspace {
            new_worktree: self.new_worktree,
            start_from_origin: self.start_from_origin,
            explicit: self.explicit,
            picked: self.picked.clone(),
            chosen: self.chosen.clone(),
            worktree_path: self.worktree_path.clone(),
        }
    }

    /// Takes on a workspace picked for the open draft elsewhere, as "New thread on {branch}" does.
    fn follow_picks(&mut self, cx: &mut Context<Self>) {
        if self.thread.is_some() || self.surface.is_none() {
            return;
        }
        let Some(picks) = self.picked_workspace(cx) else {
            return;
        };
        if picks == self.own_workspace() {
            return;
        }
        self.adopt(picks);
        if self.new_worktree && !self.refs.loaded {
            self.load_refs(cx);
        }
        self.follow_status(cx);
        self.publish(cx);
        cx.notify();
    }

    /// `resolveBranchToolbarValue` with the optimistic switch.
    pub fn active_branch(&self) -> Option<String> {
        if self.new_worktree {
            return self
                .chosen
                .clone()
                .or_else(|| self.default_base().filter(|_| !self.preparing))
                .or_else(|| self.current());
        }
        self.switching
            .clone()
            .or_else(|| match self.status.branch() {
                Some(current) => current,
                None => self.chosen.clone(),
            })
    }

    /// Hands the launch its workspace strategy (`createThread` bootstrap / `prepareWorktree`).
    fn publish(&self, cx: &mut Context<Self>) {
        if self.thread.is_some() {
            return;
        }
        // `resolveSendEnvMode`: a worktree needs a repository.
        let strategy = if self.new_worktree && self.is_repo() {
            match self.active_branch() {
                Some(base_ref) => {
                    let mut extra = Extra::new();
                    if self.start_from_origin {
                        extra.insert("startFromOrigin".into(), json!(true));
                    }
                    WorkspaceStrategy::Worktree {
                        base_ref,
                        branch: None,
                        extra,
                    }
                }
                None => WorkspaceStrategy::Root { branch: None },
            }
        } else if let Some(worktree_path) = self.worktree_path.clone() {
            WorkspaceStrategy::ExistingWorktree {
                worktree_path,
                branch: self.chosen.clone(),
            }
        } else {
            WorkspaceStrategy::Root {
                branch: self.current(),
            }
        };
        let own = self.own_workspace();
        let surface = self.surface.clone();
        self.session.update(cx, |session, cx| {
            session.draft_workspace = strategy;
            if surface.is_some() && surface == session.surface_thread_id() {
                session.edit_picks(cx, |picks| {
                    if picks.workspace.is_some() || own != Workspace::default() {
                        picks.workspace = Some(own);
                    }
                });
            }
        });
    }

    /// `vcs.listRefs` for the open picker (or the worktree default base), server-filtered: the
    /// first page, which a new query starts over from.
    fn load_refs(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let Some(input) = self.refs_input(None, cx) else {
            return;
        };
        self.refs.loading = true;
        self.refs.loading_more = false;
        let request =
            bridge::spawn(async move { client.call::<Value>("vcs.listRefs", input).await });
        self.refs_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.refs.loading = false;
                this.refs.loaded = true;
                if let Some(Ok(page)) = result {
                    this.refs.refs = Self::page_refs(&page);
                    this.refs.total = page["totalCount"].as_u64().unwrap_or_default();
                    this.refs.cursor = Some(page["nextCursor"].clone()).filter(|c| !c.is_null());
                }
                this.publish(cx);
                cx.notify();
            });
        }));
    }

    /// `onEndReached`: the next page, appended, once the list nears its end.
    fn load_next(&mut self, cx: &mut Context<Self>) {
        if self.refs.loading || self.refs.loading_more {
            return;
        }
        let Some(cursor) = self.refs.cursor.clone() else {
            return;
        };
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let Some(input) = self.refs_input(Some(cursor), cx) else {
            return;
        };
        self.refs.loading_more = true;
        let request =
            bridge::spawn(async move { client.call::<Value>("vcs.listRefs", input).await });
        self.refs_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.refs.loading_more = false;
                if let Some(Ok(page)) = result {
                    let known: std::collections::HashSet<String> = this
                        .refs
                        .refs
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect();
                    let fresh = Self::page_refs(&page)
                        .into_iter()
                        .filter(|entry| !known.contains(&entry.name));
                    this.refs.refs.extend(fresh);
                    this.refs.total = page["totalCount"].as_u64().unwrap_or(this.refs.total);
                    this.refs.cursor = Some(page["nextCursor"].clone()).filter(|c| !c.is_null());
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn refs_input(&self, cursor: Option<Value>, cx: &App) -> Option<Value> {
        let cwd = self.branch_cwd()?;
        let query = sanitize_new_ref_name(&self.query(cx));
        let mut input = json!({ "cwd": cwd, "limit": REF_PAGE });
        if !query.is_empty() {
            input["query"] = json!(query);
        }
        if let Some(cursor) = cursor {
            input["cursor"] = cursor;
        }
        Some(input)
    }

    fn page_refs(page: &Value) -> Vec<VcsRef> {
        page["refs"]
            .as_array()
            .map(|refs| refs.iter().filter_map(VcsRef::parse).collect())
            .unwrap_or_default()
    }

    /// Loads the next page when the list is within half its height of the end
    /// (`onEndReachedThreshold={0.5}`).
    fn maybe_load_next(&mut self, cx: &mut Context<Self>) {
        let offset = -f32::from(self.list_scroll.offset().y);
        let max = f32::from(self.list_scroll.max_offset().y);
        let viewport = f32::from(self.list_scroll.bounds().size.height);
        if self.refs.cursor.is_some() && max - offset <= viewport * 0.5 {
            self.load_next(cx);
        }
    }

    /// The rows the picker shows, in server order, then "Create new ref".
    fn items(&self, cx: &App) -> Vec<Item> {
        let query = self.query(cx);
        let normalized = query.to_lowercase();
        let mut items: Vec<Item> = self
            .refs
            .refs
            .iter()
            .filter(|entry| include_item(&entry.name, &normalized))
            .cloned()
            .map(Item::Ref)
            .collect();
        let name = sanitize_new_ref_name(&query);
        let exact = self.refs.refs.iter().any(|entry| entry.name == name);
        let grants = &self.session.read(cx).grants;
        let denied = grants.deny("source-control:write")
            || self.thread.is_some() && grants.deny("orchestration:operate");
        if !self.new_worktree && !query.is_empty() && !exact && !denied {
            items.push(Item::Create(query));
        }
        items
    }

    pub fn set_new_worktree(&mut self, new_worktree: bool, cx: &mut Context<Self>) {
        self.menu_open = false;
        if self.new_worktree != new_worktree {
            self.new_worktree = new_worktree;
            self.chosen = None;
            self.worktree_path = None;
            self.explicit = true;
            self.start_from_origin = new_worktree && self.session.read(cx).starts_from_origin(cx);
            if new_worktree && !self.refs.loaded {
                self.load_refs(cx);
            }
            self.follow_status(cx);
            self.publish(cx);
        }
        cx.notify();
    }

    /// The branch and folder of the project's last worktree (`resolvePreviousWorktreeSeed`).
    fn previous_worktree(&self, cx: &App) -> Option<(Option<String>, String)> {
        if self.started(cx) || !self.offers_workspaces(cx) {
            return None;
        }
        let session = self.session.read(cx);
        let project = session.current_project(cx)?;
        let threads = session.shell.threads.values();
        let latest = threads
            .filter(|thread| thread.project_id == project && thread.archived_at.is_none())
            .filter_map(|thread| {
                let path = thread
                    .worktree_path
                    .clone()
                    .filter(|path| !path.is_empty())?;
                let at = crate::time::parse_iso_ms(&thread.updated_at)?;
                (Some(&path) != self.worktree_path.as_ref())
                    .then(|| (at, thread.branch.clone(), path))
            })
            .max_by_key(|(at, _, _)| *at)?;
        Some((latest.1, latest.2))
    }

    /// Starts the draft in it; false when there is none.
    pub fn use_previous_worktree(&mut self, cx: &mut Context<Self>) -> bool {
        self.menu_open = false;
        let Some((branch, path)) = self.previous_worktree(cx) else {
            return false;
        };
        self.new_worktree = false;
        self.chosen = branch;
        self.worktree_path = Some(path);
        self.explicit = true;
        self.start_from_origin = false;
        self.follow_status(cx);
        self.publish(cx);
        cx.notify();
        true
    }

    /// Closes every menu but the machine one, which opens instead.
    fn close_menus(&mut self, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.picker_open = false;
        self.close_permissions(cx);
    }

    pub fn toggle_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_on.close();
        self.menu_open = !self.menu_open;
        self.picker_open = false;
        self.close_permissions(cx);
        self.menu_highlight = self.menu_open.then_some(usize::from(self.new_worktree));
        if self.menu_open {
            window.focus(&self.menu_focus, cx);
        }
        cx.notify();
    }

    pub fn toggle_picker(&mut self, in_card: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.run_on.close();
        self.picker_in_card = in_card;
        self.close_permissions(cx);
        self.picker_open = !self.picker_open;
        if self.picker_open {
            self.search
                .update(cx, |search, cx| search.set_value("", window, cx));
            self.highlight = None;
            self.load_refs(cx);
            let handle = self.search.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
        cx.notify();
    }

    pub fn toggle_permissions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menus(cx);
        self.run_on.close();
        let provider = self.provider(cx);
        self.permissions
            .update(cx, |menu, cx| menu.toggle(provider, window, cx));
        cx.notify();
    }

    /// The provider the composer sends to.
    fn provider(&self, cx: &App) -> Option<String> {
        let composer = self.composer.upgrade()?;
        Some(composer.read(cx).effective_model(cx)?.instance_id)
    }

    /// The workspace's glyph and name (`resolveCurrentWorkspaceLabel`).
    pub fn workspace(&self) -> (&'static str, &'static str) {
        if self.new_worktree {
            ("folder-git-2", t("New worktree"))
        } else if self.worktree_path.is_some() {
            ("folder-git", t("Current worktree"))
        } else {
            ("folder", t("Current checkout"))
        }
    }

    pub fn trigger_label(&self) -> String {
        let active = self.active_branch();
        let is_remote = active.as_ref().and_then(|name| {
            let refs = &self.refs.refs;
            let entry = refs.iter().find(|entry| &entry.name == name)?;
            Some(entry.is_remote)
        });
        branch_trigger_label(
            active.as_deref(),
            self.new_worktree,
            self.start_from_origin,
            is_remote,
        )
    }

    /// `isGitRepo`: assumed until the status says otherwise.
    pub fn is_repo(&self) -> bool {
        self.known_repo() != Some(false)
    }

    pub fn known_repo(&self) -> Option<bool> {
        self.status.local.as_ref()?["isRepo"].as_bool()
    }

    /// "No project" runs in the shared scratch folder, which never gets git.
    pub fn is_scratch(&self, cx: &App) -> bool {
        self.cwd.as_deref().is_some_and(|cwd| {
            let root = self.session.read(cx).scratch_root();
            root.is_some_and(|root| cwd.trim_end_matches('/') == root.trim_end_matches('/'))
        })
    }

    /// `offersWorkspaceModes`.
    pub fn offers_workspaces(&self, cx: &App) -> bool {
        self.is_repo() && !self.is_scratch(cx)
    }

    /// The branch selector shows: the thread's folder is a repository.
    pub fn offers_branches(&self, cx: &App) -> bool {
        self.folder().is_some() && self.offers_workspaces(cx)
    }

    /// The strip stands under a thread instead of a draft ("Keep composer context visible").
    fn started(&self, cx: &App) -> bool {
        matches!(self.session.read(cx).selection, Selection::Thread(_))
    }

    /// "New worktree" is picked and none exists yet.
    pub fn is_new_worktree(&self) -> bool {
        self.new_worktree
    }

    /// The folder the branch and the git actions belong to.
    pub fn folder(&self) -> Option<&str> {
        self.status_cwd.as_deref()
    }

    /// The model the next send uses.
    pub fn model(&self, cx: &App) -> Option<ModelSelection> {
        self.composer.upgrade()?.read(cx).effective_model(cx)
    }

    /// Follows a branch a git action created (`branchFollower.follow`).
    pub fn follow_created(&mut self, branch: String, cx: &mut Context<Self>) {
        let worktree = self.worktree_path.clone();
        self.set_branch(branch, worktree, cx);
    }

    pub fn close_popups(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.picker_open) {
            cx.notify();
        }
    }

    fn close_permissions(&self, cx: &mut Context<Self>) {
        self.permissions.update(cx, PermissionsMenu::close);
    }

    /// Types into the picker's search (debug automation).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn set_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| {
            search.set_value(query.to_owned(), window, cx);
        });
        self.highlight = (!self.query(cx).is_empty()).then_some(0);
        self.load_refs(cx);
        cx.notify();
    }

    /// Picks the picker's row at `index` (debug automation).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn pick(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(item) = self.items(cx).get(index).cloned() {
            self.select(item, cx);
        }
    }

    fn select(&mut self, item: Item, cx: &mut Context<Self>) {
        self.picker_open = false;
        cx.notify();
        match item {
            Item::Create(raw) => self.create_ref(&raw, cx),
            Item::Ref(entry) if self.denied(&entry, cx) => {}
            Item::Ref(entry) if self.new_worktree => {
                self.chosen = Some(entry.name);
                self.publish(cx);
            }
            Item::Ref(entry) if self.blocked(&entry, cx) => {}
            Item::Ref(entry) => {
                let target = self.target(&entry);
                if target.reuses && target.worktree != self.worktree_path {
                    self.set_branch(entry.name, target.worktree, cx);
                } else {
                    self.switch_ref(entry, target, cx);
                }
            }
        }
    }

    /// `resolveBranchSelectionTarget`: a ref checked out in another worktree moves the thread
    /// there, and the default branch brings it back to the project's checkout.
    fn target(&self, entry: &VcsRef) -> Target {
        if let Some(path) = &entry.worktree_path {
            return Target {
                cwd: Some(path.clone()),
                worktree: Some(path.clone()).filter(|path| Some(path) != self.cwd.as_ref()),
                reuses: true,
            };
        }
        let worktree = self.worktree_path.clone().filter(|_| !entry.is_default);
        Target {
            cwd: worktree.clone().or_else(|| self.cwd.clone()),
            worktree,
            reuses: false,
        }
    }

    /// `isWorktreeChangeBlocked`: a running turn keeps the thread in its folder.
    fn blocked(&self, entry: &VcsRef, cx: &App) -> bool {
        let running = self.thread.as_ref().is_some_and(|id| {
            let threads = &self.session.read(cx).shell.threads;
            threads.get(id).is_some_and(|t| t.active_run_id.is_some())
        });
        running && !self.new_worktree && self.target(entry).worktree != self.worktree_path
    }

    /// The connection may neither move the thread nor switch the checkout.
    fn denied(&self, entry: &VcsRef, cx: &App) -> bool {
        let grants = &self.session.read(cx).grants;
        self.thread.is_some() && grants.deny("orchestration:operate")
            || grants.deny("source-control:write")
                && !self.new_worktree
                && !self.target(entry).reuses
    }

    /// Records the picked branch and worktree on the draft, or on the thread through the server.
    fn set_branch(&mut self, branch: String, worktree: Option<String>, cx: &mut Context<Self>) {
        let Some(thread_id) = self.thread.clone() else {
            self.picked = Some(branch.clone());
            self.chosen = worktree.is_some().then_some(branch);
            self.worktree_path = worktree;
            self.follow_status(cx);
            self.publish(cx);
            cx.notify();
            return;
        };
        let this = cx.entity().downgrade();
        let fields = json!({"branch": branch, "worktreePath": worktree});
        self.session.update(cx, |session, cx| {
            session.thread_command(
                "thread.metadata.update",
                &thread_id,
                fields,
                cx,
                move |_, error, cx| {
                    if let Some(error) = error {
                        let title = "Failed to update the thread's branch";
                        let _ = this.update(cx, |this, cx| this.failed(title, Some(error), cx));
                    }
                },
            );
        });
    }

    /// `vcs.switchRef` on the checkout; the branch stream confirms it.
    fn switch_ref(&mut self, entry: VcsRef, target: Target, cx: &mut Context<Self>) {
        let (Some(cwd), Some(client)) = (target.cwd, self.session.read(cx).client().cloned())
        else {
            return;
        };
        if self.current().as_deref() == Some(entry.name.as_str())
            && target.worktree == self.worktree_path
        {
            self.set_branch(entry.name, target.worktree, cx);
            return;
        }
        self.switching = Some(entry.name.clone());
        let input = json!({ "cwd": cwd, "refName": entry.name });
        let request =
            bridge::spawn(async move { client.call::<Value>("vcs.switchRef", input).await });
        let worktree = target.worktree;
        self.finish_switch(request, worktree, t("Failed to switch ref."), cx);
    }

    /// Shows the branch Git landed on until the status stream reports it, then records it.
    fn finish_switch(
        &mut self,
        request: impl Future<Output = Option<Result<Value, t3_client::CallError>>> + 'static,
        worktree: Option<String>,
        failure: &'static str,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(reply)) => {
                    if let Some(name) = reply["refName"].as_str() {
                        this.switching = Some(name.to_owned());
                    }
                    let branch = this.switching.clone().unwrap_or_default();
                    if this.switching == this.current() {
                        this.switching = None;
                    }
                    this.refs.loaded = false;
                    this.set_branch(branch, worktree, cx);
                    cx.notify();
                }
                Some(Err(error)) => this.failed(failure, Some(error.to_string()), cx),
                None => this.failed(failure, None, cx),
            });
        })
        .detach();
    }

    /// `vcs.createRef` with `switchRef`.
    fn create_ref(&mut self, raw: &str, cx: &mut Context<Self>) {
        let name = sanitize_new_ref_name(raw);
        let client = self.session.read(cx).client().cloned();
        let (Some(cwd), Some(client)) = (self.branch_cwd(), client) else {
            return;
        };
        if name.is_empty() {
            return;
        }
        self.switching = Some(name.clone());
        let input = json!({ "cwd": cwd, "refName": name, "switchRef": true });
        let request =
            bridge::spawn(async move { client.call::<Value>("vcs.createRef", input).await });
        let worktree = self.worktree_path.clone();
        self.finish_switch(request, worktree, t("Failed to create and switch ref."), cx);
    }

    /// An error toast, as `BranchToolbarBranchSelector` raises (`stackedThreadToast`).
    fn failed(&mut self, title: &str, detail: Option<String>, cx: &mut Context<Self>) {
        self.switching = None;
        let mut toast = crate::toast::Toast::new(crate::toast::Kind::Error, title.to_owned());
        if let Some(detail) = detail {
            toast = toast.description(detail);
        }
        crate::toast::show(toast, cx);
        cx.notify();
    }

    fn on_picker_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.items(cx);
        match event.keystroke.key.as_str() {
            "down" | "up" if !items.is_empty() => {
                let last = items.len() - 1;
                let down = event.keystroke.key == "down";
                self.highlight = Some(match self.highlight {
                    None if down => 0,
                    None => last,
                    Some(at) if down => (at + 1) % items.len(),
                    Some(0) => last,
                    Some(at) => at - 1,
                });
                if let Some(at) = self.highlight {
                    self.list_scroll.scroll_to_item(at);
                    if at + 1 >= items.len().saturating_sub(4) {
                        self.load_next(cx);
                    }
                }
                cx.stop_propagation();
                cx.notify();
            }
            "enter" => {
                if let Some(item) = self.highlight.and_then(|at| items.get(at).cloned()) {
                    cx.stop_propagation();
                    self.select(item, cx);
                }
            }
            "escape" => {
                cx.stop_propagation();
                self.picker_open = false;
                window.blur(cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn choose_workspace(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == 2 {
            self.use_previous_worktree(cx);
        } else {
            self.set_new_worktree(index == 1, cx);
        }
    }

    fn on_menu_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "down" | "up" => {
                let count = 2 + usize::from(self.previous_worktree(cx).is_some());
                let step = if event.keystroke.key == "down" {
                    1
                } else {
                    count - 1
                };
                self.menu_highlight = Some((self.menu_highlight.unwrap_or(0) + step) % count);
                cx.notify();
            }
            "enter" | "space" => {
                self.choose_workspace(self.menu_highlight.unwrap_or(0), cx);
            }
            "escape" => {
                self.menu_open = false;
                cx.notify();
            }
            _ => {}
        }
    }

    /// `ComposerControl size="xs"`: `h-6 px-[7px] gap-1.5 rounded-lg text-xs`, accent on hover
    /// and while its popup is open.
    fn control(
        id: &'static str,
        icon_name: &'static str,
        label: SharedString,
        open: bool,
        compact: bool,
        theme: &Theme,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let color = strip_color(theme);
        let hover = theme.accent;
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .h(dp(24.))
            .px(dp(7.))
            .rounded(radius())
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .text_xs()
            .text_color(color)
            .when(open, |control| control.bg(hover))
            .hover(move |style| style.bg(hover))
            .child(icon(icon_name, dp(12.), color))
            // `ComposerContextLabel`: at most 240px; the branch's `MiddleTruncate`.
            .when(!compact, |control| {
                control.child(
                    div()
                        .flex()
                        .min_w_0()
                        .max_w(dp(240.))
                        .child(middle_truncate(label)),
                )
            })
    }

    /// `ThreadLinkBadge`: a glyph and a short text in the state's ink, with a list of what it
    /// stands for over it while the pointer is on either.
    fn link_badge(
        &self,
        kind: Badge,
        (glyph, tone, text): (&'static str, Hsla, String),
        list: impl FnOnce(&mut Context<Self>) -> gpui_kit::Div,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        self.badges.borrow_mut().push(text.clone());
        let hover = theme.accent;
        let tip = (self.tip == Some(kind)).then(|| {
            let card = popup(theme)
                .id("branch-badge-list")
                .font_family(crate::prefs::ui_font())
                .w(dp(320.))
                .px_1()
                .py_1()
                .text_xs()
                .text_color(theme.foreground)
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.hover_badge(kind, *hovered, cx);
                }))
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(list(cx));
            // `side="top" sideOffset={0}`: centred above the badge, kept inside the window.
            div()
                .absolute()
                .top_0()
                .left(gpui_kit::relative(0.5))
                .size_0()
                .child(
                    deferred(
                        gpui_kit::anchored()
                            .anchor(gpui_kit::Anchor::BottomCenter)
                            .snap_to_window_with_margin(dp(5.))
                            .child(card),
                    )
                    .with_priority(3),
                )
        });
        div()
            .id(kind.id())
            .relative()
            .flex()
            .items_center()
            .gap(dp(6.))
            .h(dp(24.))
            .px(dp(7.))
            .rounded(radius())
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .text_xs()
            .text_color(tone)
            .hover(move |style| style.bg(hover))
            .child(icon(glyph, dp(12.), tone))
            .child(
                div()
                    .min_w_0()
                    .when(kind == Badge::PullRequest, |text| text.max_w(dp(64.)))
                    .truncate()
                    .child(text),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.hover_badge(kind, *hovered, cx);
            }))
            .children(tip)
    }

    /// `ThreadPullRequestBadgeControl`: the thread's linked pull requests, else the branch's.
    fn pr_badge(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.session.read(cx);
        let thread = match &session.selection {
            Selection::Thread(id) => session.shell.threads.get(id),
            _ => None,
        };
        let links: Vec<Value> = thread
            .map(|thread| crate::pr_detail::links(thread).cloned().collect())
            .unwrap_or_default();
        if let Some(thread) = thread.filter(|_| !links.is_empty()) {
            let badge = session.pr_badge(thread, true, theme)?;
            let id = thread.id.clone();
            let list = |cx: &mut Context<Self>| {
                let (rows, hidden) = crate::linked_items::mini_rows(&links, theme);
                let rows = rows.into_iter().enumerate();
                let rows: Vec<_> = rows
                    .map(|(index, (url, row))| pr_line(index, url, row, theme, cx))
                    .collect();
                let more = more_in_list(hidden, id.clone(), theme, cx);
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(rows)
                    .children(more)
            };
            let shown = (badge.glyph, badge.tone, badge.text);
            let control = self.link_badge(Badge::PullRequest, shown, list, theme, cx);
            let id = id.clone();
            return Some(
                control
                    .flex_none()
                    .on_click(
                        cx.listener(
                            move |this, event: &gpui_kit::ClickEvent, _, cx| match &badge.url {
                                Some(url) => this.open_pull_request(url, event, cx),
                                None => this.open_list(id.clone(), cx),
                            },
                        ),
                    )
                    .into_any_element(),
            );
        }
        let pr = self.displayed_pr()?;
        let number = pr["number"].clone();
        let url = pr["url"].as_str()?.to_owned();
        let title = pr["title"].as_str().unwrap_or_default().to_owned();
        let state = if pr["isDraft"] == true {
            "draft"
        } else {
            "open"
        };
        let (glyph, tone) = pr_state_glyph(state, theme);
        let list = |cx: &mut Context<Self>| {
            let row = crate::linked_items::mini_row(&number, title, Some(state), 0, theme);
            div().child(pr_line(0, url.clone(), row, theme, cx))
        };
        let shown = (glyph, tone, number.to_string());
        let control = self.link_badge(Badge::PullRequest, shown, list, theme, cx);
        Some(
            control
                .flex_none()
                .on_click(
                    cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                        this.open_pull_request(&url, event, cx);
                    }),
                )
                .into_any_element(),
        )
    }

    /// `ThreadLinkedIssueBadgeControl`: the thread's linked issues; opens the Linked items tab.
    fn issue_badge(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.session.read(cx);
        let Selection::Thread(thread_id) = &session.selection else {
            return None;
        };
        let id = thread_id.clone();
        let thread = session.shell.threads.get(&id)?;
        let shown = session.issue_badge(thread, theme)?;
        let issues = thread.extra.get("issues").and_then(Value::as_array);
        let issues: Vec<(Value, Option<Value>)> = (issues.into_iter().flatten())
            .map(|link| (link.clone(), session.issue_state(link).cloned()))
            .collect();
        let in_app = session.supports("issues");
        let list = |cx: &mut Context<Self>| {
            let hidden = issues.len().saturating_sub(crate::linked_items::PREVIEW);
            let shown = issues
                .into_iter()
                .take(crate::linked_items::PREVIEW)
                .enumerate();
            let rows = shown.map(|(index, (link, state))| {
                crate::linked_items::issue_preview(index, &link, state.as_ref(), theme).on_click(
                    cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.tip = None;
                        let keys = event.modifiers();
                        let external = keys.platform || keys.control || keys.shift || keys.alt;
                        if external || !in_app {
                            cx.open_url(link["url"].as_str().unwrap_or_default());
                        } else {
                            cx.emit(OpenIssue(link.clone()));
                        }
                        cx.notify();
                    }),
                )
            });
            let rows: Vec<_> = rows.collect();
            let more = more_in_list(hidden, id.clone(), theme, cx);
            div().flex().flex_col().children(rows).children(more)
        };
        let control = self.link_badge(Badge::Issue, shown, list, theme, cx);
        let id = id.clone();
        Some(
            control
                .min_w_0()
                .max_w(dp(112.))
                .on_click(cx.listener(move |this, _, _, cx| this.open_list(id.clone(), cx)))
                .into_any_element(),
        )
    }

    fn open_list(&mut self, thread: ThreadId, cx: &mut Context<Self>) {
        self.tip = None;
        self.session.update(cx, |_, cx| {
            cx.emit(crate::session::OpenLinkedItems(thread));
        });
        cx.notify();
    }

    /// `useOpenPrLink`: in the thread's right panel unless `pullRequestLinksOpenInApp` is off or
    /// a modifier asks for the browser (`shouldOpenPullRequestExternally`).
    pub fn open_pull_request(
        &mut self,
        url: &str,
        event: &gpui_kit::ClickEvent,
        cx: &mut Context<Self>,
    ) {
        let keys = event.modifiers();
        let external = keys.platform || keys.control || keys.shift || keys.alt;
        let in_app = crate::settings::store::client_value("pullRequestLinksOpenInApp", cx)
            != Value::Bool(false);
        let thread = match &self.session.read(cx).selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        };
        match thread {
            Some(thread_id) if in_app && !external => self.session.update(cx, |_, cx| {
                cx.emit(crate::session::OpenPullRequest {
                    thread_id,
                    url: url.to_owned(),
                });
            }),
            _ => cx.open_url(url),
        }
    }

    /// The pointer came to a badge or its list, or left one: the list opens after the tooltip
    /// delay, and stays while the pointer crosses from one to the other.
    fn hover_badge(&mut self, badge: Badge, hovered: bool, cx: &mut Context<Self>) {
        let shown = self.tip == Some(badge);
        if hovered == shown {
            self.tip_task = None;
            return;
        }
        let wait = if hovered { 300 } else { 100 };
        self.tip_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(wait))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.tip = hovered.then_some(badge);
                cx.notify();
            });
        }));
    }

    fn workspace_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let previous = self.previous_worktree(cx);
        let option =
            |index: usize, icon_name: &'static str, label: &'static str, branch: Option<String>| {
                let selected = usize::from(self.new_worktree) == index;
                let highlighted = self.menu_highlight == Some(index);
                div()
                    .id(("workspace-option", index))
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .h(dp(29.))
                    .px_2()
                    .rounded(dp(4.))
                    .cursor_pointer()
                    .text_sm()
                    .text_color(theme.foreground)
                    // `SelectItem`: the picked one keeps its fill when it is highlighted.
                    .when(highlighted, |row| row.bg(theme.accent))
                    .when(selected, |row| row.bg(theme.foreground.opacity(0.08)))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            this.menu_highlight = Some(index);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_workspace(index, cx);
                    }))
                    .child(icon(icon_name, dp(12.), theme.muted_foreground))
                    .child(match branch {
                        Some(branch) => div().flex().flex_col().min_w_0().child(label).child(
                            div()
                                .min_w_0()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(middle_truncate(branch)),
                        ),
                        None => div().child(label),
                    })
            };
        popup(theme)
            .id("workspace-menu")
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.on_menu_key(event, cx);
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger {
                    this.menu_open = false;
                    cx.notify();
                }
            }))
            .p_1()
            .child(
                div()
                    .px_2()
                    .py(dp(6.))
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(t("Workspace")),
            )
            .child(option(0, "folder", t("Current checkout"), None))
            .child(option(1, "folder-git-2", t("New worktree"), None))
            .children(previous.map(|(branch, _)| {
                let height = if branch.is_some() { 45. } else { 29. };
                option(2, "history", t("Previous worktree"), branch).h(dp(height))
            }))
            .into_any_element()
    }

    /// The ref picker's popup, `width` wide.
    pub fn picker(
        &self,
        width: f32,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let items = self.items(cx);
        let active = self.active_branch();
        let project_cwd = self.cwd.clone();
        let underline = if self.search.read(cx).focus_handle(cx).is_focused(window) {
            theme.primary
        } else {
            theme.border.opacity(0.7)
        };
        let mut notice = false;
        let rows = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let highlighted = self.highlight == Some(index);
                let (label, badge, selected) = match item {
                    Item::Ref(entry) => {
                        let badge = ref_badge(entry, project_cwd.as_deref());
                        // The row's label column, less the badge and its gap.
                        let room = px(width - 36.)
                            - badge.map_or(px(0.), |badge| {
                                crate::ui::text_width(badge, dp(10.), window) + dp(8.)
                            });
                        (
                            div().whitespace_nowrap().child(crate::ui::fit_middle(
                                &entry.name,
                                room,
                                dp(14.),
                                window,
                            )),
                            badge,
                            active.as_deref() == Some(entry.name.as_str()),
                        )
                    }
                    Item::Create(raw) => (
                        div()
                            .truncate()
                            .child(tr!("Create new ref \"{}\"", _ = sanitize_new_ref_name(raw))),
                        None,
                        false,
                    ),
                };
                let item = item.clone();
                let blocked = matches!(&item, Item::Ref(entry) if self.blocked(entry, cx));
                notice |= blocked;
                let denied = matches!(&item, Item::Ref(entry) if self.denied(entry, cx));
                div()
                    .id(("ref", index))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .h(dp(28.))
                    .px_2()
                    .rounded(dp(4.))
                    .map(|row| {
                        if blocked || denied {
                            row.opacity(0.64)
                        } else {
                            row.cursor_pointer()
                        }
                    })
                    .text_sm()
                    .text_color(theme.foreground)
                    .when(selected, |row| row.bg(theme.foreground.opacity(0.06)))
                    .when(highlighted, |row| row.bg(theme.foreground.opacity(0.09)))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            this.highlight = Some(index);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.select(item.clone(), cx)))
                    .child(div().flex().flex_1().min_w_0().child(label))
                    .children(badge.map(|badge| {
                        div()
                            .flex_none()
                            .text_size(dp(10.))
                            .line_height(dp(14.))
                            .text_color(theme.muted_foreground.opacity(0.45))
                            .child(badge)
                    }))
            })
            .map(IntoElement::into_any_element)
            .collect::<Vec<_>>();
        let status = |text: SharedString| {
            div()
                .px_3()
                .py_2()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let status_text: Option<SharedString> = if self.refs.loading && !self.refs.loaded {
            Some(t("Loading refs...").into())
        } else if self.refs.loading_more {
            Some(t("Loading more refs...").into())
        } else if self.refs.cursor.is_some() {
            Some(
                tr!(
                    "Showing {shown} of {total} refs",
                    shown = self.refs.refs.len(),
                    total = self.refs.total
                )
                .into(),
            )
        } else {
            None
        };
        let empty = items.is_empty() && self.refs.loaded;
        popup(theme)
            .id("ref-picker")
            .w(px(width))
            .max_h(dp(368.))
            .flex()
            .flex_col()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_picker_key(event, window, cx);
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger {
                    this.picker_open = false;
                    cx.notify();
                }
            }))
            .child(
                div().flex_none().px_3().pt(dp(10.)).child(
                    // `-translate-y-px`: drawn 1px up without moving the list.
                    div()
                        .relative()
                        .top(px(-1.))
                        .pb(dp(6.))
                        .border_b_1()
                        .border_color(underline)
                        .child(div().absolute().top(dp(6.)).left_0().child(icon(
                            "search",
                            dp(16.),
                            theme.muted_foreground.opacity(0.55),
                        )))
                        .child(
                            div().flex().items_center().h(dp(26.)).child(
                                Input::new(&self.search)
                                    .appearance(false)
                                    .xsmall()
                                    .pl(dp(20.))
                                    .pr_0()
                                    .text_sm(),
                            ),
                        ),
                ),
            )
            .when(empty, |popup| {
                popup.child(
                    div()
                        .p_2()
                        .text_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(t("No refs found.")),
                )
            })
            .when(!items.is_empty(), |popup| {
                popup.child(div().p_1().min_h_0().child(self.ref_list(rows, theme, cx)))
            })
            .when(self.new_worktree, |popup| {
                popup.child(self.origin_control(theme, cx))
            })
            .children(
                notice.then(|| status(t("Stop the current turn to switch worktrees.").into())),
            )
            .children(status_text.map(status))
            .into_any_element()
    }

    /// The scrolled rows (`max-h-56` with the `p-1` wrapper: 216px), the next page loading near
    /// the end, and `getVirtualizedScrollFadeClassName`'s 24px fades.
    fn ref_list(&self, rows: Vec<AnyElement>, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        div()
            .relative()
            .child(
                div()
                    .id("ref-list")
                    .max_h(dp(216.))
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .on_scroll(cx.listener(|this, _, _, cx| {
                        this.maybe_load_next(cx);
                        cx.notify();
                    }))
                    .pl_1()
                    .pr(dp(6.))
                    .py_2()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .child(crate::ui::scroll_fades(&self.list_scroll, 24., theme.glass))
            .into_any_element()
    }

    /// "Start from remote" under the list while choosing a worktree base.
    fn origin_control(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let checked = self.start_from_origin;
        // `Switch size="sm"`: a 14px thumb in a 26x16 track.
        let track = if checked { theme.primary } else { theme.input };
        let thumb = if checked || !theme.is_dark() {
            theme.background
        } else {
            theme.muted_foreground
        };
        div()
            .id("start-from-origin")
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .cursor_pointer()
            .text_xs()
            .on_click(cx.listener(|this, _, _, cx| {
                this.start_from_origin = !this.start_from_origin;
                this.publish(cx);
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(icon("refresh-cw", dp(12.), theme.muted_foreground))
                    .child(crate::i18n::meaning(
                        0x24f2_07ab_3dee_1a15,
                        "Start from remote",
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .w(dp(26.))
                    .h(dp(16.))
                    .p(dp(2.))
                    .rounded_full()
                    .bg(track)
                    .when(checked, Styled::justify_end)
                    .child(div().size(dp(12.)).rounded_full().bg(thumb)),
            )
            .into_any_element()
    }
}

/// `PULL_REQUEST_STATE_PRESENTATION`: the glyph and ink per state.
pub fn pr_state_glyph(state: &str, theme: &Theme) -> (&'static str, Hsla) {
    let dark = theme.is_dark();
    let ink = |light: u32, dark_hex: u32, dark_alpha: f32| -> Hsla {
        if dark {
            gpui_kit::rgba((dark_hex << 8) | (dark_alpha * 255.).round() as u32).into()
        } else {
            gpui_kit::rgb(light).into()
        }
    };
    match state {
        // emerald-600 / emerald-300/90
        "open" => ("git-pull-request-arrow", ink(0x059669, 0x5ee9b5, 0.9)),
        // zinc-500 / zinc-400/80
        "draft" => ("git-pull-request-draft", ink(0x71717b, 0x9f9fa9, 0.8)),
        // red-600 / red-300/90
        "closed" => ("git-pull-request-closed", ink(0xe7000b, 0xffa2a2, 0.9)),
        // violet-600 / violet-300/90
        _ => ("git-merge", ink(0x7f22fe, 0xc4b4ff, 0.9)),
    }
}

/// A pull request's line in a badge's list, which opens it.
fn pr_line(
    index: usize,
    url: String,
    row: gpui_kit::Div,
    theme: &Theme,
    cx: &mut Context<BranchToolbar>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(("badge-pr", index))
        .px_1()
        .py_1()
        .rounded(dp(4.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(row)
        .on_click(
            cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                cx.stop_propagation();
                this.tip = None;
                this.open_pull_request(&url, event, cx);
                cx.notify();
            }),
        )
}

/// `LinkedItemsOverflow`.
fn more_in_list(
    hidden: usize,
    thread: ThreadId,
    theme: &Theme,
    cx: &mut Context<BranchToolbar>,
) -> Option<gpui_kit::Stateful<gpui_kit::Div>> {
    let label = tr!("+{} more in Linked items", _ = hidden);
    (hidden > 0).then(|| {
        crate::settings::widgets::ghost_button("badge-more", None, Some(label.into()), 24., theme)
            .mt_1()
            .w_full()
            .justify_start()
            .text_color(theme.muted_foreground)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.open_list(thread.clone(), cx);
            }))
    })
}

/// The strip's text: `text-foreground/70 dark:text-muted-foreground`.
fn strip_color(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        theme.muted_foreground
    } else {
        theme.foreground.opacity(0.7)
    }
}

/// `dropdown-glass rounded-lg` with its shadow (opaque here: GPUI has no backdrop blur).
impl Render for BranchToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let (_, mode) = self
            .session
            .read(cx)
            .compatible_runtime_mode(self.provider(cx).as_deref(), cx);
        let (mode_label, mode_icon) = crate::ui::runtime_mode_label(mode);
        let permissions_open = self.permissions.read(cx).open;
        let started = self.started(cx);
        let (workspace_icon, workspace_label) = self.workspace();
        let folder = self
            .worktree_path
            .as_deref()
            .and_then(|path| path.split(['/', '\\']).rfind(|part| !part.is_empty()));
        // `resolveLockedWorkspaceLabel`.
        let locked_label = match folder {
            Some(folder) => folder.to_owned(),
            None if self.new_worktree => workspace_label.to_owned(),
            None => t("Local checkout").to_owned(),
        };
        // `ComposerContextLabel` caps it at 240px; `MiddleTruncate` keeps the last segment.
        let branch_label = crate::ui::fit_middle(&self.trigger_label(), dp(240.), dp(12.), window);
        let track_trigger = |this: &mut Self, hovered: &bool, cx: &mut Context<Self>| {
            this.over_trigger = *hovered;
            cx.notify();
        };
        let offers_workspaces = self.offers_workspaces(cx);
        let offers_branches = self.cwd.is_some() && self.is_repo();
        self.badges.borrow_mut().clear();
        let pr_badge = self.pr_badge(&theme, cx);
        let issue_badge = self.issue_badge(&theme, cx);
        // `labelsOverflow`: every label hides (icons only) when the strip can't hold them all,
        // and comes back only with 16px to spare.
        let label_width = |label: &str| f32::from(crate::ui::text_width(label, dp(12.), window));
        let mut needed = Vec::new();
        if let Some((label, ..)) = self.run_on_label(cx) {
            needed.push(label_width(&label));
        }
        if offers_workspaces {
            needed.push(label_width(if started {
                &locked_label
            } else {
                workspace_label
            }));
        }
        if offers_branches {
            needed.push(label_width(&branch_label));
        }
        if !started {
            needed.push(label_width(mode_label));
        }
        needed.extend(self.badges.borrow().iter().map(|text| label_width(text)));
        let needed = needed
            .iter()
            .map(|label| CONTROL_CHROME + label.min(240.))
            .sum::<f32>()
            + 4. * (needed.len() as f32 - 1.);
        let available = self.strip_width.get() - 16.;
        let compact = if self.compact {
            needed > available - 16.
        } else {
            needed > available
        };
        self.compact = compact;
        let workspace = div()
            .relative()
            .flex_none()
            .child(
                Self::control(
                    "workspace-trigger",
                    workspace_icon,
                    workspace_label.into(),
                    self.menu_open,
                    compact,
                    &theme,
                )
                .on_hover(cx.listener(move |this, hovered, _, cx| track_trigger(this, hovered, cx)))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_menu(window, cx))),
            )
            .children(self.menu_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(dp(28.))
                        .left_0()
                        .min_w(dp(133.))
                        .child(self.workspace_menu(&theme, cx)),
                )
                .with_priority(1)
            }));
        let branch = div()
            .relative()
            .flex_none()
            .child(
                Self::control(
                    "branch-trigger",
                    "git-branch",
                    branch_label,
                    self.picker_open,
                    compact,
                    &theme,
                )
                .on_hover(cx.listener(move |this, hovered, _, cx| track_trigger(this, hovered, cx)))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_picker(false, window, cx))),
            )
            .children((self.picker_open && !self.picker_in_card).then(|| {
                deferred(
                    div()
                        .absolute()
                        .bottom(dp(28.))
                        .right_0()
                        .child(self.picker(320., &theme, window, cx)),
                )
                .with_priority(1)
            }));
        let permissions = div()
            .relative()
            .flex_none()
            .child(
                Self::control(
                    "draft-runtime-mode",
                    mode_icon,
                    mode_label.into(),
                    permissions_open,
                    compact,
                    &theme,
                )
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    let hovered = *hovered;
                    this.permissions
                        .update(cx, |menu, _| menu.over_trigger = hovered);
                }))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_permissions(window, cx))),
            )
            .children(permissions_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .bottom(dp(28.))
                        .right_0()
                        .child(self.permissions.clone()),
                )
                .with_priority(1)
            }));
        let run_on = self.run_on_control(compact, &theme, cx);
        // `Separator`: `h-3.5 mx-0.5`.
        let divider = (run_on.is_some() && offers_workspaces)
            .then(|| div().mx(dp(2.)).h(dp(14.)).w(px(1.)).bg(theme.border));
        let wide = self.strip_width.get() >= XL_SURFACE;
        let measured = self.strip_width.clone();
        let toolbar = cx.entity().downgrade();
        div()
            .relative()
            .flex()
            .items_center()
            .w_full()
            .px_2()
            .pt_2()
            .gap_1()
            .child(
                gpui_kit::canvas(
                    move |bounds, window, cx| {
                        let width = f32::from(bounds.size.width);
                        // A new width repaints once (the @xl push and the labels' fit).
                        if (measured.replace(width) - width).abs() >= 1. {
                            let toolbar = toolbar.clone();
                            window.defer(cx, move |_, cx| {
                                let _ = toolbar.update(cx, |_, cx| cx.notify());
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(run_on)
            .children(divider)
            .when(offers_workspaces, |strip| {
                strip.child(if started {
                    let path = self.worktree_path.clone().map(Into::into);
                    run_on::resting(
                        "workspace",
                        workspace_icon,
                        locked_label.into(),
                        path,
                        compact,
                        &theme,
                    )
                } else {
                    workspace.into_any_element()
                })
            })
            .when(wide, |strip| strip.child(div().flex_1()))
            .children(pr_badge)
            .children(issue_badge)
            .when(offers_branches, |strip| strip.child(branch))
            .when(!wide, |strip| strip.child(div().flex_1()))
            .when(!started, |strip| strip.child(permissions))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_names_and_search_follow_the_web() {
        assert_eq!(sanitize_new_ref_name("  my new\tidea "), "my-new-idea");
        assert!(include_item("feature/login", "login"));
        assert!(include_item("feature/new-idea", "new idea"));
        assert!(!include_item("main", "login"));
        assert_eq!(branch_trigger_label(None, false, false, None), "Select ref");
        assert_eq!(
            branch_trigger_label(Some("main"), false, false, None),
            "main"
        );
        assert_eq!(
            branch_trigger_label(Some("main"), true, false, None),
            "From main"
        );
        assert_eq!(
            branch_trigger_label(Some("main"), true, true, Some(false)),
            "From main (remote)"
        );
    }
}
