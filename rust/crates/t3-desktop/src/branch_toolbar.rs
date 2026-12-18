//! The draft's context strip under the composer (`BranchToolbar.tsx`,
//! `BranchToolbarBranchSelector.tsx`, `BranchPicker.tsx`): where the thread runs (the current
//! checkout or a new worktree), the ref picker, and the permission mode.

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable as _, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, deferred, div,
    px,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::t3_protocol::commands::WorkspaceStrategy;
use t3_client::t3_protocol::common::RuntimeMode;
use t3_client::t3_protocol::serde_util::Extra;

use crate::bridge::{self, Pump};
use crate::session::{Selection, Session};
use crate::theme::{RADIUS, Theme};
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
        None => "Select ref".into(),
        Some(branch) if new_worktree => {
            if start_from_origin && is_remote == Some(false) {
                format!("From {branch} (remote)")
            } else {
                format!("From {branch}")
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
struct VcsStatus {
    local: Option<Value>,
    remote: Option<Value>,
}

impl VcsStatus {
    fn apply(&mut self, event: &Value) {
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
    /// The strip's last laid-out width: `@xl/composer-surface` (36rem) pushes the branch right.
    strip_width: std::rc::Rc<std::cell::Cell<f32>>,
    /// The labels are hidden (`data-compact`), kept for the expand hysteresis.
    compact: bool,
    /// The draft's project root the branch stream and ref list follow.
    cwd: Option<String>,
    /// `subscribeVcsStatus` on the checkout the thread runs in (`branchCwd`).
    status: VcsStatus,
    status_cwd: Option<String>,
    status_stream: Option<(Pump, Task<()>)>,
    /// The draft's own branch (`draftThread.branch`), set by a pick on the checkout; the branch's
    /// pull request shows only while it names the checked-out branch.
    picked: Option<String>,
    /// "New worktree" instead of the current checkout.
    new_worktree: bool,
    /// The worktree base (or, on the checkout, the branch an existing worktree holds).
    chosen: Option<String>,
    /// A ref checked out in another worktree was picked: the thread runs there.
    worktree_path: Option<String>,
    start_from_origin: bool,
    /// The branch a switch is moving to, shown until the stream reports it.
    switching: Option<String>,
    refs: RefList,
    refs_task: Option<Task<()>>,
    list_scroll: ScrollHandle,
    permissions_open: bool,
    /// Hover previews a mode's name and description before a pick.
    permissions_preview: Option<RuntimeMode>,
    permissions_focus: FocusHandle,
    /// The pull request badge's hover card: shown after the tooltip delay.
    pr_tip: bool,
    pr_tip_task: Option<Task<()>>,
    menu_open: bool,
    menu_highlight: Option<usize>,
    menu_focus: FocusHandle,
    picker_open: bool,
    highlight: Option<usize>,
    search: Entity<InputState>,
    /// The pointer is over a trigger, so its click (not the outside-press) toggles the popup.
    over_trigger: bool,
    _subscriptions: Vec<Subscription>,
}

impl BranchToolbar {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search refs..."));
        let subscriptions = vec![
            cx.observe(&session, |this, _, cx| this.sync(cx)),
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.highlight = (!this.query(cx).is_empty()).then_some(0);
                    this.load_refs(cx);
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            session,
            strip_width: std::rc::Rc::new(std::cell::Cell::new(f32::MAX)),
            compact: false,
            cwd: None,
            status: VcsStatus::default(),
            status_cwd: None,
            status_stream: None,
            picked: None,
            new_worktree: false,
            chosen: None,
            worktree_path: None,
            start_from_origin: false,
            switching: None,
            refs: RefList::default(),
            refs_task: None,
            list_scroll: ScrollHandle::new(),
            permissions_open: false,
            permissions_preview: None,
            permissions_focus: cx.focus_handle(),
            pr_tip: false,
            pr_tip_task: None,
            menu_open: false,
            menu_highlight: None,
            menu_focus: cx.focus_handle(),
            picker_open: false,
            highlight: None,
            search,
            over_trigger: false,
            _subscriptions: subscriptions,
        };
        this.sync(cx);
        this
    }

    /// Follows the draft's project: a new project resets the strip and resubscribes.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let cwd = match &session.selection {
            Selection::Draft(project) if session.client().is_some() => {
                session.project_root(project)
            }
            _ => None,
        };
        if cwd == self.cwd {
            self.take_seed(cx);
            return;
        }
        self.cwd = cwd;
        self.status = VcsStatus::default();
        self.status_cwd = None;
        self.status_stream = None;
        self.picked = None;
        self.new_worktree = false;
        self.chosen = None;
        self.worktree_path = None;
        self.start_from_origin = false;
        self.switching = None;
        self.refs = RefList::default();
        self.refs_task = None;
        self.menu_open = false;
        self.picker_open = false;
        self.permissions_open = false;
        self.take_seed(cx);
        self.follow_status(cx);
        self.publish(cx);
        cx.notify();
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
        if cwd == self.status_cwd && self.status_stream.is_some() {
            return;
        }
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

    /// The draft's branch (`activeThreadBranch`): the worktree base, the existing worktree's
    /// branch, or what a pick on the checkout set.
    fn thread_branch(&self) -> Option<String> {
        if self.new_worktree {
            return self.chosen.clone().or_else(|| self.default_base());
        }
        if self.worktree_path.is_some() {
            return self.chosen.clone();
        }
        self.picked.clone()
    }

    /// `resolveDisplayedThreadPr`: the checkout's open pull request, while the draft's branch is
    /// the one shown and the one checked out.
    fn displayed_pr(&self) -> Option<&Value> {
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

    /// "New thread on {branch}": the draft starts in the thread's worktree on its branch.
    fn take_seed(&mut self, cx: &mut Context<Self>) {
        let Some((worktree_path, branch)) = self
            .session
            .update(cx, |session, _| session.draft_seed.take())
        else {
            return;
        };
        self.new_worktree = false;
        self.chosen = Some(branch);
        self.worktree_path = worktree_path;
        self.follow_status(cx);
        self.publish(cx);
        cx.notify();
    }

    /// `resolveBranchToolbarValue` with the optimistic switch.
    fn active_branch(&self) -> Option<String> {
        if self.new_worktree {
            return self
                .chosen
                .clone()
                .or_else(|| self.default_base())
                .or_else(|| self.current());
        }
        if self.worktree_path.is_some() {
            return self.chosen.clone();
        }
        self.switching.clone().or_else(|| self.current())
    }

    /// Hands the launch its workspace strategy (`createThread` bootstrap / `prepareWorktree`).
    fn publish(&self, cx: &mut Context<Self>) {
        let strategy = if self.new_worktree {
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
        self.session.update(cx, |session, _| {
            session.draft_workspace = strategy;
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
        if !self.new_worktree && !query.is_empty() && !exact {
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
            // `resolveNewDraftStartFromOrigin` with `newWorktreesStartFromOrigin`'s default.
            self.start_from_origin = new_worktree;
            if new_worktree && !self.refs.loaded {
                self.load_refs(cx);
            }
            self.follow_status(cx);
            self.publish(cx);
        }
        cx.notify();
    }

    pub fn toggle_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = !self.menu_open;
        self.picker_open = false;
        self.permissions_open = false;
        self.menu_highlight = self.menu_open.then_some(usize::from(self.new_worktree));
        if self.menu_open {
            window.focus(&self.menu_focus, cx);
        }
        cx.notify();
    }

    pub fn toggle_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.permissions_open = false;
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
        self.menu_open = false;
        self.picker_open = false;
        self.permissions_open = !self.permissions_open;
        self.permissions_preview = None;
        if self.permissions_open {
            window.focus(&self.permissions_focus, cx);
        }
        cx.notify();
    }

    fn set_runtime_mode(&mut self, mode: RuntimeMode, cx: &mut Context<Self>) {
        self.permissions_open = false;
        self.permissions_preview = None;
        self.session.update(cx, |session, cx| {
            session.draft_runtime_mode = mode;
            cx.notify();
        });
        cx.notify();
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
            Item::Ref(entry) if self.new_worktree => {
                self.chosen = Some(entry.name);
                self.publish(cx);
            }
            Item::Ref(entry) => {
                let secondary = entry
                    .worktree_path
                    .clone()
                    .filter(|path| Some(path) != self.cwd.as_ref());
                if let Some(path) = secondary {
                    self.worktree_path = Some(path);
                    self.chosen = Some(entry.name);
                    self.follow_status(cx);
                    self.publish(cx);
                } else {
                    self.worktree_path = None;
                    self.follow_status(cx);
                    self.switch_ref(entry, cx);
                }
            }
        }
    }

    /// `vcs.switchRef` on the checkout; the branch stream confirms it.
    fn switch_ref(&mut self, entry: VcsRef, cx: &mut Context<Self>) {
        let (Some(cwd), Some(client)) = (self.cwd.clone(), self.session.read(cx).client().cloned())
        else {
            return;
        };
        if self.current().as_deref() == Some(entry.name.as_str()) {
            self.picked = Some(entry.name);
            return;
        }
        self.switching = Some(entry.name.clone());
        let input = json!({ "cwd": cwd, "refName": entry.name });
        let request =
            bridge::spawn(async move { client.call::<Value>("vcs.switchRef", input).await });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(reply)) => {
                    if let Some(name) = reply["refName"].as_str() {
                        this.switching = Some(name.to_owned());
                    }
                    this.picked = this.switching.clone();
                    if this.switching == this.current() {
                        this.switching = None;
                    }
                    cx.notify();
                }
                Some(Err(error)) => {
                    this.failed("Failed to switch ref.", Some(error.to_string()), cx);
                }
                None => this.failed("Failed to switch ref.", None, cx),
            });
        })
        .detach();
    }

    /// `vcs.createRef` with `switchRef`.
    fn create_ref(&mut self, raw: &str, cx: &mut Context<Self>) {
        let name = sanitize_new_ref_name(raw);
        let (Some(cwd), Some(client)) = (self.cwd.clone(), self.session.read(cx).client().cloned())
        else {
            return;
        };
        if name.is_empty() {
            return;
        }
        self.switching = Some(name.clone());
        let input = json!({ "cwd": cwd, "refName": name, "switchRef": true });
        let request =
            bridge::spawn(async move { client.call::<Value>("vcs.createRef", input).await });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(reply)) => {
                    if let Some(name) = reply["refName"].as_str() {
                        this.switching = Some(name.to_owned());
                    }
                    this.picked = this.switching.clone();
                    if this.switching == this.current() {
                        this.switching = None;
                    }
                    this.refs.loaded = false;
                    cx.notify();
                }
                Some(Err(error)) => {
                    this.failed(
                        "Failed to create and switch ref.",
                        Some(error.to_string()),
                        cx,
                    );
                }
                None => this.failed("Failed to create and switch ref.", None, cx),
            });
        })
        .detach();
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

    fn on_menu_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "down" | "up" => {
                let at = self.menu_highlight.unwrap_or(0);
                self.menu_highlight = Some(1 - at.min(1));
                cx.notify();
            }
            "enter" | "space" => {
                let new_worktree = self.menu_highlight == Some(1);
                self.set_new_worktree(new_worktree, cx);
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
            .gap(px(6.))
            .h(px(24.))
            .px(px(7.))
            .rounded(RADIUS)
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .text_xs()
            .text_color(color)
            .when(open, |control| control.bg(hover))
            .hover(move |style| style.bg(hover))
            .child(icon(icon_name, px(12.), color))
            // `ComposerContextLabel`: at most 240px; the branch's `MiddleTruncate`.
            .when(!compact, |control| {
                control.child(
                    div()
                        .flex()
                        .min_w_0()
                        .max_w(px(240.))
                        .child(middle_truncate(label)),
                )
            })
    }

    /// `ThreadPullRequestBadgeControl`: the state glyph and number in the state's ink, linking
    /// to the pull request; hover shows it with its title (`ThreadPullRequestMiniListItem`).
    fn pr_badge(&self, pr: &Value, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let number = pr["number"].as_u64()?;
        let url = pr["url"].as_str()?.to_owned();
        let title: SharedString = pr["title"].as_str().unwrap_or_default().to_owned().into();
        let draft = pr["isDraft"].as_bool() == Some(true);
        let (glyph, tone) = pr_state_glyph(if draft { "draft" } else { "open" }, theme);
        let hover = theme.accent;
        Some(
            div()
                .id("branch-pr-badge")
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .h(px(24.))
                .px(px(7.))
                .rounded(RADIUS)
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .cursor_pointer()
                .text_xs()
                .text_color(tone)
                .hover(move |style| style.bg(hover))
                .child(icon(glyph, px(12.), tone))
                .child(div().max_w(px(64.)).truncate().child(number.to_string()))
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.hover_pr(*hovered, cx);
                }))
                .on_click(
                    cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                        this.open_pull_request(&url, event, cx);
                    }),
                )
                .when(self.pr_tip, |badge| {
                    badge.child(
                        // `side="top" sideOffset={0}`: centred above the badge, kept inside the
                        // window.
                        div()
                            .absolute()
                            .top_0()
                            .left(gpui_kit::relative(0.5))
                            .size_0()
                            .child(
                                deferred(
                                    gpui_kit::anchored()
                                        .anchor(gpui_kit::Anchor::BottomCenter)
                                        .snap_to_window_with_margin(px(5.))
                                        .child(pr_tip(glyph, tone, number, title, theme)),
                                )
                                .with_priority(3),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    /// `useOpenPrLink`: in the thread's right panel unless `pullRequestLinksOpenInApp` is off or
    /// a modifier asks for the browser (`shouldOpenPullRequestExternally`).
    fn open_pull_request(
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

    fn hover_pr(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            self.pr_tip_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(300))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.pr_tip = true;
                    cx.notify();
                });
            }));
        } else {
            self.pr_tip_task = None;
            if std::mem::take(&mut self.pr_tip) {
                cx.notify();
            }
        }
    }

    fn workspace_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let option = |index: usize, icon_name: &'static str, label: &'static str| {
            let selected = usize::from(self.new_worktree) == index;
            let highlighted = self.menu_highlight == Some(index);
            div()
                .id(("workspace-option", index))
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(29.))
                .px_2()
                .rounded(px(4.))
                .cursor_pointer()
                .text_sm()
                .text_color(theme.foreground)
                .when(selected, |row| row.bg(theme.foreground.opacity(0.08)))
                .when(highlighted, |row| row.bg(theme.accent))
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        this.menu_highlight = Some(index);
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_new_worktree(index == 1, cx);
                }))
                .child(icon(icon_name, px(12.), theme.muted_foreground))
                .child(label)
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
                    .py(px(6.))
                    .text_xs()
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child("Workspace"),
            )
            .child(option(0, "folder", "Current checkout"))
            .child(option(1, "folder-git-2", "New worktree"))
            .into_any_element()
    }

    fn picker(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let items = self.items(cx);
        let active = self.active_branch();
        let project_cwd = self.cwd.clone();
        let underline = if self.search.read(cx).focus_handle(cx).is_focused(window) {
            theme.primary
        } else {
            theme.border.opacity(0.7)
        };
        let rows = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let highlighted = self.highlight == Some(index);
                let (label, badge, selected) = match item {
                    Item::Ref(entry) => {
                        let badge = ref_badge(entry, project_cwd.as_deref());
                        // The row's 284px label column, less the badge and its gap.
                        let room = px(284.)
                            - badge.map_or(px(0.), |badge| {
                                crate::ui::text_width(badge, px(10.), window) + px(8.)
                            });
                        (
                            div().whitespace_nowrap().child(crate::ui::fit_middle(
                                &entry.name,
                                room,
                                px(14.),
                                window,
                            )),
                            badge,
                            active.as_deref() == Some(entry.name.as_str()),
                        )
                    }
                    Item::Create(raw) => (
                        div()
                            .truncate()
                            .child(format!("Create new ref \"{}\"", sanitize_new_ref_name(raw))),
                        None,
                        false,
                    ),
                };
                let item = item.clone();
                div()
                    .id(("ref", index))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .h(px(28.))
                    .px_2()
                    .rounded(px(4.))
                    .cursor_pointer()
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
                            .text_size(px(10.))
                            .line_height(px(14.))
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
            Some("Loading refs...".into())
        } else if self.refs.loading_more {
            Some("Loading more refs...".into())
        } else if self.refs.cursor.is_some() {
            Some(
                format!(
                    "Showing {} of {} refs",
                    self.refs.refs.len(),
                    self.refs.total
                )
                .into(),
            )
        } else {
            None
        };
        let empty = items.is_empty() && self.refs.loaded;
        popup(theme)
            .id("ref-picker")
            .w(px(320.))
            .max_h(px(368.))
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
                div().flex_none().px_3().pt(px(10.)).child(
                    // `-translate-y-px`: drawn 1px up without moving the list.
                    div()
                        .relative()
                        .top(px(-1.))
                        .pb(px(6.))
                        .border_b_1()
                        .border_color(underline)
                        .child(div().absolute().top(px(6.)).left_0().child(icon(
                            "search",
                            px(16.),
                            theme.muted_foreground.opacity(0.55),
                        )))
                        .child(
                            div().h(px(26.)).pl(px(20.)).text_sm().child(
                                Input::new(&self.search).appearance(false).px_0().h(px(26.)),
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
                        .child("No refs found."),
                )
            })
            .when(!items.is_empty(), |popup| {
                popup.child(div().p_1().min_h_0().child(self.ref_list(
                    rows,
                    items.len(),
                    theme,
                    cx,
                )))
            })
            .when(self.new_worktree, |popup| {
                popup.child(self.origin_control(theme, cx))
            })
            .children(status_text.map(status))
            .into_any_element()
    }

    /// The scrolled rows (`max-h-56` with the `p-1` wrapper: 216px), the next page loading near
    /// the end, and `getVirtualizedScrollFadeClassName`'s 24px fades at each edge it can still
    /// scroll past (painted over the rows in the popup colour; GPUI has no masks).
    fn ref_list(
        &self,
        rows: Vec<AnyElement>,
        count: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const ROW: f32 = 28.;
        const PAD: f32 = 8.;
        const LIST_MAX: f32 = 216.;
        const FADE: f32 = 24.;
        let content = count as f32 * ROW + 2. * PAD;
        let overflow = (content - LIST_MAX).max(0.);
        let scrolled = (-f32::from(self.list_scroll.offset().y)).clamp(0., overflow);
        let top = scrolled.min(FADE);
        let bottom = (overflow - scrolled).min(FADE);
        let bg = theme.popover;
        let clear = bg.opacity(0.);
        let fade = |angle: f32, size: f32| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .h(px(size))
                .bg(gpui_kit::linear_gradient(
                    angle,
                    gpui_kit::linear_color_stop(clear, 0.),
                    gpui_kit::linear_color_stop(bg, 1.),
                ))
        };
        div()
            .relative()
            .child(
                div()
                    .id("ref-list")
                    .max_h(px(LIST_MAX))
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .on_scroll(cx.listener(|this, _, _, cx| {
                        this.maybe_load_next(cx);
                        cx.notify();
                    }))
                    .pl_1()
                    .pr(px(6.))
                    .py_2()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .when(top > 0., |list| list.child(fade(0., top).top_0()))
            .when(bottom > 0., |list| {
                list.child(fade(180., bottom).bottom_0())
            })
            .into_any_element()
    }

    /// `ComposerContextPermissions`' menu (`ComposerPermissionsSection`): the four modes as one
    /// segmented row, then the shown mode's name and description (hover previews another).
    fn permissions_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        const MODES: [RuntimeMode; 4] = [
            RuntimeMode::ApprovalRequired,
            RuntimeMode::AutoAcceptEdits,
            RuntimeMode::Auto,
            RuntimeMode::FullAccess,
        ];
        let current = self.session.read(cx).draft_runtime_mode;
        let shown = self.permissions_preview.unwrap_or(current);
        let (shown_label, _) = crate::ui::runtime_mode_label(shown);
        let description = runtime_mode_description(shown);
        let options = MODES.iter().enumerate().map(|(index, &mode)| {
            let checked = mode == current;
            let (label, mode_icon) = crate::ui::runtime_mode_label(mode);
            let color = if checked {
                theme.foreground
            } else {
                theme.muted_foreground
            };
            let hover = theme.accent;
            let hover_ink = theme.foreground;
            div()
                .id(("runtime-mode", index))
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .h(px(24.))
                .cursor_pointer()
                .when(index == 0, |item| item.rounded_l(px(6.)))
                .when(index == MODES.len() - 1, |item| item.rounded_r(px(6.)))
                .when(checked, |item| item.bg(theme.input.opacity(0.72)))
                .when(!checked, move |item| {
                    item.hover(move |style| style.bg(hover).text_color(hover_ink))
                })
                .text_color(color)
                .tooltip(crate::ui::tip(label))
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.permissions_preview = hovered.then_some(mode);
                    cx.notify();
                }))
                .on_click(cx.listener(move |this, _, _, cx| this.set_runtime_mode(mode, cx)))
                .child(
                    gpui_kit::svg()
                        .path(SharedString::from(format!("icons/{mode_icon}.svg")))
                        .size(px(14.))
                        .flex_none()
                        .text_color(color),
                )
        });
        popup(theme)
            .id("permissions-menu")
            .track_focus(&self.permissions_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.permissions_open = false;
                    cx.notify();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger {
                    this.permissions_open = false;
                    cx.notify();
                }
            }))
            .p_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(288.))
                    .gap(px(6.))
                    .px_2()
                    .py(px(6.))
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Permissions"),
                    )
                    .child(
                        div()
                            .flex()
                            .p(px(2.))
                            .rounded(RADIUS)
                            .bg(theme.input.opacity(0.4))
                            .children(options),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .text_color(if shown == current {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(shown_label),
                            )
                            .child(
                                div()
                                    .min_h(px(32.))
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(theme.muted_foreground)
                                    .child(description),
                            ),
                    ),
            )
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
                    .gap(px(6.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(icon("refresh-cw", px(12.), theme.muted_foreground))
                    .child("Start from remote"),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .w(px(26.))
                    .h(px(16.))
                    .p(px(2.))
                    .rounded_full()
                    .bg(track)
                    .when(checked, Styled::justify_end)
                    .child(div().size(px(12.)).rounded_full().bg(thumb)),
            )
            .into_any_element()
    }
}

/// `runtimeModeConfig[mode].description`.
fn runtime_mode_description(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::ApprovalRequired => "Ask before commands and file changes.",
        RuntimeMode::AutoAcceptEdits => "Auto-approve edits, ask before other actions.",
        RuntimeMode::Auto => "Supported providers approve routine actions; others still ask.",
        RuntimeMode::FullAccess => "Allow commands and edits without prompts.",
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

/// The badge's hover card: `variant="glass"` tooltip, `w-80`, one mini-list row.
fn pr_tip(
    glyph: &'static str,
    tone: Hsla,
    number: u64,
    title: SharedString,
    theme: &Theme,
) -> gpui_kit::Div {
    popup(theme)
        .font_family(crate::assets::UI_FONT)
        .w(px(320.))
        .px_2()
        .py_1()
        .text_xs()
        .text_color(theme.foreground)
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .px_1()
                .py_1()
                .rounded(px(4.))
                .child(icon(glyph, px(12.), tone))
                .child(
                    div()
                        .flex_none()
                        .font_family(crate::assets::MONO_FONT)
                        .child(format!("#{number}")),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.foreground.opacity(0.75))
                        .child(title),
                ),
        )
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
        let (mode_label, mode_icon) =
            crate::ui::runtime_mode_label(self.session.read(cx).draft_runtime_mode);
        let session = self.session.clone();
        let (workspace_icon, workspace_label) = if self.new_worktree {
            ("folder-git-2", "New worktree")
        } else if self.worktree_path.is_some() {
            ("folder-git", "Current worktree")
        } else {
            ("folder", "Current checkout")
        };
        let active = self.active_branch();
        let is_remote = active.as_ref().and_then(|name| {
            self.refs
                .refs
                .iter()
                .find(|entry| &entry.name == name)
                .map(|entry| entry.is_remote)
        });
        let branch_label = branch_trigger_label(
            active.as_deref(),
            self.new_worktree,
            self.start_from_origin,
            is_remote,
        );
        // `ComposerContextLabel` caps it at 240px; `MiddleTruncate` keeps the last segment.
        let branch_label = crate::ui::fit_middle(&branch_label, px(240.), px(12.), window);
        let track_trigger = |this: &mut Self, hovered: &bool, cx: &mut Context<Self>| {
            this.over_trigger = *hovered;
            cx.notify();
        };
        // `isGitRepo` assumes a repository until the status says otherwise; "No project" never
        // offers workspace modes (`offersWorkspaceModes`).
        let is_repo = self
            .status
            .local
            .as_ref()
            .and_then(|local| local["isRepo"].as_bool())
            .unwrap_or(true);
        let is_scratch = self.cwd.as_deref().is_some_and(|cwd| {
            session
                .read(cx)
                .scratch_root()
                .is_some_and(|root| cwd.trim_end_matches('/') == root.trim_end_matches('/'))
        });
        // `labelsOverflow`: every label hides (icons only) when the strip can't hold them all,
        // and comes back only with 16px to spare.
        let label_width = |label: &str| f32::from(crate::ui::text_width(label, px(12.), window));
        let mut needed = Vec::new();
        if is_repo && !is_scratch {
            needed.push(label_width(workspace_label));
        }
        if self.cwd.is_some() && is_repo {
            needed.push(label_width(&branch_label));
        }
        needed.push(label_width(mode_label));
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
                        .top(px(28.))
                        .left_0()
                        .min_w(px(133.))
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
                .on_click(cx.listener(|this, _, window, cx| this.toggle_picker(window, cx))),
            )
            .children(self.picker_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .bottom(px(28.))
                        .right_0()
                        .child(self.picker(&theme, window, cx)),
                )
                .with_priority(1)
            }));
        let pr_badge = self
            .displayed_pr()
            .cloned()
            .and_then(|pr| self.pr_badge(&pr, &theme, cx));
        let permissions = div()
            .relative()
            .flex_none()
            .child(
                Self::control(
                    "draft-runtime-mode",
                    mode_icon,
                    mode_label.into(),
                    self.permissions_open,
                    compact,
                    &theme,
                )
                .on_hover(cx.listener(move |this, hovered, _, cx| track_trigger(this, hovered, cx)))
                .on_click(cx.listener(|this, _, window, cx| this.toggle_permissions(window, cx))),
            )
            .children(self.permissions_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .bottom(px(28.))
                        .right_0()
                        .child(self.permissions_menu(&theme, cx)),
                )
                .with_priority(1)
            }));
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
            .when(is_repo && !is_scratch, |strip| strip.child(workspace))
            .when(wide, |strip| strip.child(div().flex_1()))
            .children(pr_badge)
            .when(self.cwd.is_some() && is_repo, |strip| strip.child(branch))
            .when(!wide, |strip| strip.child(div().flex_1()))
            .child(permissions)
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
