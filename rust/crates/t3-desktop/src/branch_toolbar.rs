//! The draft's context strip under the composer (`BranchToolbar.tsx`,
//! `BranchToolbarBranchSelector.tsx`, `BranchPicker.tsx`): where the thread runs (the current
//! checkout or a new worktree), the ref picker, and the permission mode.

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, BoxShadow, Context, Entity, FocusHandle, Focusable as _,
    FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, deferred, div,
    point, px,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::t3_protocol::commands::WorkspaceStrategy;
use t3_client::t3_protocol::serde_util::Extra;

use crate::bridge::{self, Pump};
use crate::session::{Selection, Session};
use crate::theme::{RADIUS, Theme};
use crate::ui::{icon, theme};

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
    has_next: bool,
    loading: bool,
    loaded: bool,
}

pub struct BranchToolbar {
    session: Entity<Session>,
    /// The draft's project root the branch stream and ref list follow.
    cwd: Option<String>,
    /// `subscribeVcsBranch`: `None` until it reports; the inner `None` is a detached HEAD.
    branch: Option<Option<String>>,
    branch_stream: Option<(Pump, Task<()>)>,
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
            cwd: None,
            branch: None,
            branch_stream: None,
            new_worktree: false,
            chosen: None,
            worktree_path: None,
            start_from_origin: false,
            switching: None,
            refs: RefList::default(),
            refs_task: None,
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
            return;
        }
        self.cwd = cwd.clone();
        self.branch = None;
        self.branch_stream = None;
        self.new_worktree = false;
        self.chosen = None;
        self.worktree_path = None;
        self.start_from_origin = false;
        self.switching = None;
        self.refs = RefList::default();
        self.refs_task = None;
        self.menu_open = false;
        self.picker_open = false;
        if let (Some(cwd), Some(client)) = (cwd, self.session.read(cx).client().cloned())
            && let Ok(subscription) =
                client.stream::<Value>("subscribeVcsBranch", json!({ "cwd": cwd }))
        {
            let (pump, mut rx) = bridge::pump(subscription);
            let task = cx.spawn(async move |this, cx| {
                while let Some(batch) = rx.recv().await {
                    let alive = this.update(cx, |this, cx| {
                        for event in batch {
                            if let Ok(StreamEvent::Item(event)) = event {
                                let repo = event["isRepo"].as_bool() == Some(true);
                                let name = event["refName"].as_str().map(str::to_owned);
                                this.branch = Some(name.filter(|_| repo));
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
            self.branch_stream = Some((pump, task));
        }
        self.publish(cx);
        cx.notify();
    }

    fn current(&self) -> Option<String> {
        self.branch.clone().flatten()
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

    /// `vcs.listRefs` for the open picker (or the worktree default base), server-filtered.
    fn load_refs(&mut self, cx: &mut Context<Self>) {
        let (Some(cwd), Some(client)) = (self.cwd.clone(), self.session.read(cx).client().cloned())
        else {
            return;
        };
        let query = sanitize_new_ref_name(&self.query(cx));
        let mut input = json!({ "cwd": cwd, "limit": REF_PAGE });
        if !query.is_empty() {
            input["query"] = json!(query);
        }
        self.refs.loading = true;
        let request =
            bridge::spawn(async move { client.call::<Value>("vcs.listRefs", input).await });
        self.refs_task = Some(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.refs.loading = false;
                this.refs.loaded = true;
                if let Some(Ok(page)) = result {
                    this.refs.refs = page["refs"]
                        .as_array()
                        .map(|refs| refs.iter().filter_map(VcsRef::parse).collect())
                        .unwrap_or_default();
                    this.refs.total = page["totalCount"].as_u64().unwrap_or_default();
                    this.refs.has_next = !page["nextCursor"].is_null();
                }
                this.publish(cx);
                cx.notify();
            });
        }));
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
            self.publish(cx);
        }
        cx.notify();
    }

    pub fn toggle_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = !self.menu_open;
        self.picker_open = false;
        self.menu_highlight = self.menu_open.then_some(usize::from(self.new_worktree));
        if self.menu_open {
            window.focus(&self.menu_focus, cx);
        }
        cx.notify();
    }

    pub fn toggle_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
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
                    self.publish(cx);
                } else {
                    self.worktree_path = None;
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
            .child(div().max_w(px(240.)).truncate().child(label))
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
        let rows = items.iter().enumerate().map(|(index, item)| {
            let highlighted = self.highlight == Some(index);
            let (label, badge, selected) = match item {
                Item::Ref(entry) => (
                    SharedString::from(entry.name.clone()),
                    ref_badge(entry, project_cwd.as_deref()),
                    active.as_deref() == Some(entry.name.as_str()),
                ),
                Item::Create(raw) => (
                    format!("Create new ref \"{}\"", sanitize_new_ref_name(raw)).into(),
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
                .child(div().flex_1().min_w_0().truncate().child(label))
                .children(badge.map(|badge| {
                    div()
                        .flex_none()
                        .text_size(px(10.))
                        .line_height(px(14.))
                        .text_color(theme.muted_foreground.opacity(0.45))
                        .child(badge)
                }))
        });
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
        } else if self.refs.has_next {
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
                popup.child(
                    div().p_1().min_h_0().child(
                        div()
                            .id("ref-list")
                            .max_h(px(224.))
                            .overflow_y_scroll()
                            .pl_1()
                            .pr(px(6.))
                            .py_2()
                            .flex()
                            .flex_col()
                            .children(rows),
                    ),
                )
            })
            .when(self.new_worktree, |popup| {
                popup.child(self.origin_control(theme, cx))
            })
            .children(status_text.map(status))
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

/// The strip's text: `text-foreground/70 dark:text-muted-foreground`.
fn strip_color(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        theme.muted_foreground
    } else {
        theme.foreground.opacity(0.7)
    }
}

/// `dropdown-glass rounded-lg` with its shadow (opaque here: GPUI has no backdrop blur).
fn popup(theme: &Theme) -> gpui_kit::Div {
    let (border, shadow) = if theme.is_dark() {
        (
            gpui_kit::white().opacity(0.1),
            BoxShadow {
                color: gpui_kit::black().opacity(0.8),
                offset: point(px(0.), px(18.)),
                blur_radius: px(44.),
                spread_radius: px(-18.),
                inset: false,
            },
        )
    } else {
        (
            theme.foreground.opacity(0.1),
            BoxShadow {
                color: gpui_kit::black().opacity(0.55),
                offset: point(px(0.), px(16.)),
                blur_radius: px(40.),
                spread_radius: px(-18.),
                inset: false,
            },
        )
    };
    div()
        .rounded(RADIUS)
        .border_1()
        .border_color(border)
        .bg(theme.popover)
        .shadow(vec![shadow])
        .overflow_hidden()
}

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
        let track_trigger = |this: &mut Self, hovered: &bool, cx: &mut Context<Self>| {
            this.over_trigger = *hovered;
            cx.notify();
        };
        let workspace = div()
            .relative()
            .flex_none()
            .child(
                Self::control(
                    "workspace-trigger",
                    workspace_icon,
                    workspace_label.into(),
                    self.menu_open,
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
                    branch_label.into(),
                    self.picker_open,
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
        let permissions = Self::control(
            "draft-runtime-mode",
            mode_icon,
            mode_label.into(),
            false,
            &theme,
        )
        .on_click(move |_, _, cx| {
            session.update(cx, Session::cycle_draft_runtime_mode);
        });
        div()
            .flex()
            .items_center()
            .w_full()
            .px_2()
            .pt_2()
            .gap_1()
            .child(workspace)
            .child(div().flex_1())
            .when(self.cwd.is_some(), |strip| strip.child(branch))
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
