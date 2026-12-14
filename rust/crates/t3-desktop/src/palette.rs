//! The command palette (`CommandPalette.tsx` on `ui/command.tsx` and `CommandPaletteContent.tsx`):
//! a search field, grouped results and a key-hint footer in a glass dialog. It lists the commands
//! this client can run, recent threads, and with a query also threads, projects and submenu
//! options.

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, BoxShadow, Context, Entity,
    EventEmitter, FontWeight, HighlightStyle, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    StyledText, Subscription, Window, div, point, px, relative,
};
use serde_json::Value;
use t3_client::t3_protocol::common::{ProjectId, ThreadId};
use t3_client::t3_protocol::shell::ThreadShell;

use crate::project_icon::project_icon;
use crate::session::{Selection, Session};
use crate::theme::{AppearanceMode, RADIUS, RADIUS_2XL, Theme};
use crate::ui::{icon, provider_icon, theme};

/// `RECENT_THREAD_LIMIT`.
const RECENT_THREAD_LIMIT: usize = 12;
/// `PALETTE_THREAD_LIMIT`.
const THREAD_LIMIT: usize = 20;
/// `PALETTE_SECONDARY_LIMIT`.
const SECONDARY_LIMIT: usize = 3;
/// `max-h-105`.
const DIALOG_MAX_HEIGHT: f32 = 420.;
/// The environment's `projectEnvironmentLocationById` label: this client's one connection is
/// its primary environment.
const LOCATION: &str = "Local";

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Root,
    NewThreadIn,
    Appearance,
}

#[derive(Clone)]
enum Act {
    NewThread(ProjectId),
    Open(View),
    Thread(ThreadId),
    Project(ProjectId),
    Appearance(AppearanceMode),
}

#[derive(Clone)]
enum ItemIcon {
    Lucide(&'static str),
    Project(ProjectId),
}

#[derive(Clone)]
enum Detail {
    None,
    /// `ThreadCommandSubtitle`, inline after the title.
    Thread {
        project: Option<ProjectId>,
        project_title: Option<String>,
        branch: Option<String>,
        worktree: bool,
        provider: String,
        current: bool,
    },
    /// `ProjectLocationDescription`, below the title.
    Location {
        current: bool,
        root: String,
    },
    /// `Current` at the row's end (the appearance in use).
    Current,
}

#[derive(Clone)]
struct Item {
    key: String,
    icon: ItemIcon,
    title: SharedString,
    /// The byte range drawn `font-semibold` ("New thread in **demo**").
    bold: Option<std::ops::Range<usize>>,
    terms: Vec<String>,
    detail: Detail,
    timestamp: Option<String>,
    /// The web's label spec (`mod+shift+n`), from the server's keybindings when it sent them.
    shortcut: Option<String>,
    submenu: bool,
    /// Listed last in its group (the open thread).
    secondary: bool,
    act: Act,
}

struct Group {
    label: &'static str,
    items: Vec<Item>,
}

pub enum PaletteEvent {
    /// Close the palette; `focus_composer` when the action opened a thread or draft.
    Close { focus_composer: bool },
}

pub struct Palette {
    session: Entity<Session>,
    input: Entity<InputState>,
    view: View,
    /// The root query, given back when a submenu is left (the view stack keeps it).
    root_query: String,
    highlight: Option<String>,
    scroll: ScrollHandle,
    /// Set while the close transition plays; the workspace drops the palette after `MOTION`.
    leaving: bool,
    _subscriptions: Vec<Subscription>,
}

/// `transition-all duration-200 ease-in-out` on the backdrop and popup. GPUI can't scale a div,
/// so the popup's `scale-98` start is left out; both fade.
pub const MOTION: std::time::Duration = std::time::Duration::from_millis(200);

impl EventEmitter<PaletteEvent> for Palette {}

impl Palette {
    pub fn new(session: Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search commands, projects, and threads...")
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let subscriptions = vec![cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.highlight = None;
                this.scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        })];
        Self {
            session,
            input,
            view: View::Root,
            root_query: String::new(),
            highlight: None,
            scroll: ScrollHandle::new(),
            leaving: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn leave(&mut self, cx: &mut Context<Self>) {
        self.leaving = true;
        cx.notify();
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    fn set_view(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        let query = if view == View::Root {
            std::mem::take(&mut self.root_query)
        } else {
            if self.view == View::Root {
                self.root_query = self.query(cx);
            }
            String::new()
        };
        self.view = view;
        self.highlight = None;
        self.scroll.set_offset(point(px(0.), px(0.)));
        let placeholder = if view == View::Root {
            "Search commands, projects, and threads..."
        } else {
            "Search..."
        };
        self.input.update(cx, |input, cx| {
            input.set_value(query, window, cx);
            input.set_placeholder(placeholder, window, cx);
        });
        cx.notify();
    }

    /// Automation: types into the search field.
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn set_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value(query, window, cx));
        self.highlight = None;
        cx.notify();
    }

    fn project_items(
        &self,
        session: &Session,
        prefix: &str,
        current: Option<&ProjectId>,
    ) -> Vec<Item> {
        session
            .shell
            .projects
            .iter()
            .map(|project| Item {
                key: format!("{prefix}:{}", project.id),
                icon: ItemIcon::Project(project.id.clone()),
                title: project.title.clone().into(),
                bold: None,
                terms: vec![
                    project.title.clone(),
                    project.workspace_root.clone(),
                    LOCATION.to_owned(),
                ],
                detail: Detail::Location {
                    current: current == Some(&project.id),
                    root: project.workspace_root.clone(),
                },
                timestamp: None,
                shortcut: None,
                submenu: false,
                secondary: false,
                act: if prefix == "project" {
                    Act::Project(project.id.clone())
                } else {
                    Act::NewThread(project.id.clone())
                },
            })
            .collect()
    }

    fn appearance_items(cx: &App) -> Vec<Item> {
        let current = crate::appearance_mode(cx);
        AppearanceMode::ALL
            .into_iter()
            .map(|mode| Item {
                key: format!("appearance:{}", mode.label()),
                icon: ItemIcon::Lucide(mode.icon()),
                title: mode.label().into(),
                bold: None,
                terms: vec![mode.label().to_owned(), "appearance".into(), "mode".into()],
                detail: if mode == current {
                    Detail::Current
                } else {
                    Detail::None
                },
                timestamp: None,
                shortcut: None,
                submenu: false,
                secondary: false,
                act: Act::Appearance(mode),
            })
            .collect()
    }

    fn action_items(
        &self,
        session: &Session,
        current_project: Option<&ProjectId>,
        cx: &App,
    ) -> Vec<Item> {
        let mut items = Vec::new();
        if !session.shell.projects.is_empty() {
            if let Some(project) = current_project.and_then(|id| {
                session
                    .shell
                    .projects
                    .iter()
                    .find(|project| &project.id == id)
            }) {
                let stem = "New thread in ";
                let title = format!("{stem}{}", project.title);
                items.push(Item {
                    key: "action:new-thread".into(),
                    icon: ItemIcon::Lucide("square-pen"),
                    bold: Some(stem.len()..title.len()),
                    terms: vec![
                        title.clone(),
                        "new thread".into(),
                        "chat".into(),
                        "create".into(),
                        "draft".into(),
                    ],
                    title: title.into(),
                    detail: Detail::None,
                    timestamp: None,
                    shortcut: crate::keybindings::shortcut("chat.newLocal", "mod+shift+n", cx),
                    submenu: false,
                    secondary: false,
                    act: Act::NewThread(project.id.clone()),
                });
            }
            items.push(Item {
                key: "action:new-thread-in".into(),
                icon: ItemIcon::Lucide("square-pen"),
                title: "New thread in...".into(),
                bold: None,
                terms: [
                    "New thread in...",
                    "new thread",
                    "project",
                    "pick",
                    "choose",
                    "select",
                ]
                .map(str::to_owned)
                .to_vec(),
                detail: Detail::None,
                timestamp: None,
                shortcut: None,
                submenu: true,
                secondary: false,
                act: Act::Open(View::NewThreadIn),
            });
        }
        items.push(Item {
            key: "action:change-appearance".into(),
            icon: ItemIcon::Lucide("monitor"),
            title: "Change appearance".into(),
            bold: None,
            terms: [
                "Change appearance",
                "change appearance",
                "light",
                "dark",
                "system",
                "mode",
                "toggle",
            ]
            .map(str::to_owned)
            .to_vec(),
            detail: Detail::None,
            timestamp: None,
            shortcut: crate::keybindings::shortcut("appearance.cycle", "mod+alt+shift+a", cx),
            submenu: true,
            secondary: false,
            act: Act::Open(View::Appearance),
        });
        items
    }

    /// `buildThreadActionItems` over the searchable threads, most recently used first.
    fn thread_items(&self, session: &Session, now: i64) -> Vec<Item> {
        let current = match &session.selection {
            Selection::Thread(id) => Some(id),
            _ => None,
        };
        let mut threads: Vec<&ThreadShell> = session
            .shell
            .threads
            .values()
            .filter(|thread| searchable(thread))
            .collect();
        threads.sort_by_cached_key(|thread| std::cmp::Reverse(recent_use(thread)));
        threads
            .into_iter()
            .map(|thread| {
                let project = session
                    .shell
                    .projects
                    .iter()
                    .find(|project| project.id == thread.project_id);
                let is_current = current == Some(&thread.id);
                let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
                let stamp = field("latestUserMessageAt").unwrap_or(&thread.updated_at);
                Item {
                    key: format!("thread:{}", thread.id),
                    icon: ItemIcon::Lucide("message-square"),
                    title: thread.title.clone().into(),
                    bold: None,
                    terms: [
                        Some(thread.title.clone()),
                        project.map(|project| project.title.clone()),
                        thread.branch.clone(),
                    ]
                    .into_iter()
                    .flatten()
                    .collect(),
                    detail: Detail::Thread {
                        project: project.map(|project| project.id.clone()),
                        project_title: project.map(|project| project.title.clone()),
                        branch: thread.branch.clone(),
                        worktree: thread
                            .worktree_path
                            .as_deref()
                            .is_some_and(|path| !path.trim().is_empty()),
                        provider: thread.provider_instance_id.clone(),
                        current: is_current,
                    },
                    timestamp: Some(crate::time::relative_ago(stamp, now)),
                    shortcut: None,
                    submenu: false,
                    secondary: is_current,
                    act: Act::Thread(thread.id.clone()),
                }
            })
            .collect()
    }

    /// The groups to show: the view's own groups for an empty query, else ranked matches
    /// (`filterCommandPaletteGroups`).
    fn groups(&self, cx: &App) -> (Vec<Group>, bool) {
        let session = self.session.read(cx);
        let query = self.query(cx);
        let actions_only = query.starts_with('>');
        let query = query
            .strip_prefix('>')
            .unwrap_or(&query)
            .trim()
            .to_lowercase();
        let current_project = session.current_project(cx);
        let now = crate::time::now();
        let actions = self.action_items(session, current_project.as_ref(), cx);
        let view_groups = match self.view {
            View::Root => {
                let current_thread = match &session.selection {
                    Selection::Thread(id) => Some(format!("thread:{id}")),
                    _ => None,
                };
                let recent: Vec<Item> = self
                    .thread_items(session, now)
                    .into_iter()
                    .filter(|item| Some(&item.key) != current_thread.as_ref())
                    .take(RECENT_THREAD_LIMIT)
                    .collect();
                let mut groups = vec![Group {
                    label: "Actions",
                    items: actions.clone(),
                }];
                if !recent.is_empty() && !actions_only {
                    groups.push(Group {
                        label: "Recent Threads",
                        items: recent,
                    });
                }
                groups
            }
            View::NewThreadIn => vec![Group {
                label: "Projects",
                items: self.project_items(session, "new-thread-in", current_project.as_ref()),
            }],
            View::Appearance => vec![Group {
                label: "Change appearance",
                items: Self::appearance_items(cx),
            }],
        };
        if query.is_empty() {
            return (view_groups, actions_only);
        }
        if self.view != View::Root {
            let scoped = rank(view_groups, &query, |_| usize::MAX);
            if !scoped.is_empty() {
                return (scoped, actions_only);
            }
        }
        let mut searchable = vec![Group {
            label: "Actions",
            items: actions.clone(),
        }];
        if !actions_only {
            let mut nested = Vec::new();
            let top_level: Vec<&str> = actions.iter().map(|item| item.title.as_ref()).collect();
            for (parent, children) in [
                (
                    "New thread in...",
                    self.project_items(session, "new-thread-in", None),
                ),
                ("Change appearance", Self::appearance_items(cx)),
            ] {
                if !actions.iter().any(|item| item.title.as_ref() == parent) {
                    continue;
                }
                let stem = parent.trim_end_matches("...");
                if stem.to_lowercase().starts_with(&query) {
                    continue;
                }
                let prefix = if stem == parent {
                    format!("{stem}: ")
                } else {
                    format!("{} ", stem.trim_end())
                };
                for child in children {
                    let title = format!("{prefix}{}", child.title);
                    if top_level.contains(&title.as_str()) {
                        continue;
                    }
                    nested.push(Item {
                        terms: vec![title.clone()],
                        title: title.into(),
                        ..child
                    });
                }
            }
            searchable.push(Group {
                label: "Suggestions",
                items: nested,
            });
            searchable.push(Group {
                label: "Threads",
                items: self.thread_items(session, now),
            });
            searchable.push(Group {
                label: "Projects",
                items: self.project_items(session, "project", None),
            });
        }
        let threads_match = searchable
            .iter()
            .find(|group| group.label == "Threads")
            .is_some_and(|group| group.items.iter().any(|item| score(item, &query).is_some()));
        let groups = rank(searchable, &query, |label| match label {
            "Threads" => THREAD_LIMIT,
            "Suggestions" => SECONDARY_LIMIT,
            _ if threads_match => SECONDARY_LIMIT,
            _ => usize::MAX,
        });
        (groups, actions_only)
    }

    fn items(&self, cx: &App) -> Vec<Item> {
        self.groups(cx)
            .0
            .into_iter()
            .flat_map(|group| group.items)
            .collect()
    }

    fn highlighted_index(&self, items: &[Item]) -> Option<usize> {
        if items.is_empty() {
            return None;
        }
        Some(
            self.highlight
                .as_ref()
                .and_then(|key| items.iter().position(|item| &item.key == key))
                .unwrap_or(0),
        )
    }

    fn run(&mut self, item: Item, window: &mut Window, cx: &mut Context<Self>) {
        let focus_composer = match item.act {
            Act::Open(view) => {
                self.set_view(view, window, cx);
                return;
            }
            Act::NewThread(project) => {
                self.session
                    .update(cx, |session, cx| session.start_draft(project, cx));
                true
            }
            Act::Thread(thread) => {
                self.session
                    .update(cx, |session, cx| session.select_thread(thread, cx));
                true
            }
            Act::Project(project) => {
                let latest = {
                    let session = self.session.read(cx);
                    session
                        .shell
                        .threads
                        .values()
                        .filter(|thread| {
                            thread.project_id == project
                                && searchable(thread)
                                && thread.settled_override.as_deref() != Some("settled")
                        })
                        .max_by_key(|thread| recent_use(thread))
                        .map(|thread| thread.id.clone())
                };
                self.session.update(cx, |session, cx| match latest {
                    Some(thread) => session.select_thread(thread, cx),
                    None => session.start_draft(project, cx),
                });
                true
            }
            Act::Appearance(mode) => {
                crate::set_appearance_mode(mode, cx);
                false
            }
        };
        cx.emit(PaletteEvent::Close { focus_composer });
    }

    /// Runs a key on the palette; false when the search field keeps it.
    pub fn key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let items = self.items(cx);
        match key {
            "up" | "down" => {
                let Some(at) = self.highlighted_index(&items) else {
                    return true;
                };
                let last = items.len() - 1;
                let next = match (key, at) {
                    ("down", at) if at == last => 0,
                    ("down", at) => at + 1,
                    (_, 0) => last,
                    (_, at) => at - 1,
                };
                self.highlight = Some(items[next].key.clone());
                self.scroll_to(next, cx);
                cx.notify();
            }
            "enter" => {
                if let Some(at) = self.highlighted_index(&items) {
                    self.run(items[at].clone(), window, cx);
                }
            }
            "escape" => cx.emit(PaletteEvent::Close {
                focus_composer: false,
            }),
            "backspace" if self.view != View::Root && self.query(cx).is_empty() => {
                self.set_view(View::Root, window, cx);
            }
            _ => return false,
        }
        true
    }

    /// `scrollCommandPaletteRowIntoView`: the first item scrolls to the top.
    fn scroll_to(&self, item_index: usize, cx: &App) {
        if item_index == 0 {
            self.scroll.set_offset(point(px(0.), px(0.)));
            return;
        }
        let mut row = 0;
        let mut seen = 0;
        for group in self.groups(cx).0 {
            row += 1;
            if item_index < seen + group.items.len() {
                self.scroll.scroll_to_item(row + item_index - seen);
                return;
            }
            seen += group.items.len();
            row += group.items.len();
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.shift {
            return;
        }
        if self.key(&event.keystroke.key, window, cx) {
            cx.stop_propagation();
        }
    }
}

/// `filterSearchableThreads`.
fn searchable(thread: &ThreadShell) -> bool {
    let extra = |name: &str| thread.extra.get(name).filter(|value| !value.is_null());
    thread.archived_at.is_none()
        && thread.deleted_at.is_none()
        && thread.is_listed()
        && extra("delegatedFrom").is_none()
        && extra("handoff")
            .and_then(|handoff| handoff.get("state"))
            .and_then(Value::as_str)
            != Some("departed")
}

/// `threadRecentUse`: the later of the user's last message and the last open.
fn recent_use(thread: &ThreadShell) -> i64 {
    let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
    let activity = field("latestUserAuthoredMessageAt")
        .or_else(|| field("latestUserMessageAt"))
        .unwrap_or(&thread.created_at);
    let activity = crate::time::parse_iso_ms(activity).unwrap_or(0);
    let opened = thread
        .extra
        .get("opens")
        .and_then(|opens| opens.get("openedAt"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    activity.max(opened)
}

/// A simplified `scoreSearchTerms`: every query word has to start a word in some term (or,
/// weaker, appear inside one); a term equal to the whole query ranks first.
fn score(item: &Item, query: &str) -> Option<f32> {
    let terms: Vec<String> = item.terms.iter().map(|term| term.to_lowercase()).collect();
    if terms.iter().any(|term| term == query) {
        return Some(3.);
    }
    let mut total = 0.;
    for token in query.split_whitespace() {
        let best = terms
            .iter()
            .filter_map(|term| {
                let words = term.split(|c: char| !c.is_alphanumeric());
                let mut best: Option<f32> = None;
                for word in words {
                    let quality = if word == token {
                        1.
                    } else if word.starts_with(token) {
                        0.8
                    } else {
                        continue;
                    };
                    best = Some(best.map_or(quality, |b: f32| b.max(quality)));
                }
                best.or_else(|| term.contains(token).then_some(0.3))
            })
            .fold(None, |best: Option<f32>, quality| {
                Some(best.map_or(quality, |b| b.max(quality)))
            })?;
        total += best;
    }
    Some(total / query.split_whitespace().count().max(1) as f32)
}

/// `rankSearchGroups` (simplified): matching items by score, groups by their best match, and
/// on equal matches the given group order.
fn rank(groups: Vec<Group>, query: &str, limit: impl Fn(&str) -> usize) -> Vec<Group> {
    let mut ranked: Vec<(f32, Group)> = groups
        .into_iter()
        .filter_map(|group| {
            let mut items: Vec<(f32, Item)> = group
                .items
                .into_iter()
                .filter_map(|item| score(&item, query).map(|score| (score, item)))
                .collect();
            items.sort_by(|a, b| a.1.secondary.cmp(&b.1.secondary).then(b.0.total_cmp(&a.0)));
            let best = items
                .iter()
                .filter(|(_, item)| !item.secondary)
                .map(|(score, _)| *score)
                .fold(0., f32::max);
            let items: Vec<Item> = items
                .into_iter()
                .take(limit(group.label))
                .map(|(_, item)| item)
                .collect();
            (!items.is_empty()).then_some((
                best,
                Group {
                    label: group.label,
                    items,
                },
            ))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    ranked.into_iter().map(|(_, group)| group).collect()
}

/// A shortcut's keys as the web labels them (`shortcutLabelForCommand`, split per key).
fn shortcut_keys(spec: &str) -> Vec<String> {
    let mac = cfg!(target_os = "macos");
    spec.split('+')
        .map(|part| {
            match (part, mac) {
                ("mod", true) => "⌘",
                ("mod", false) => "Ctrl",
                ("shift", true) => "⇧",
                ("shift", false) => "Shift",
                ("alt", true) => "⌥",
                ("alt", false) => "Alt",
                _ => return part.to_uppercase(),
            }
            .to_owned()
        })
        .collect()
}

/// `Kbd`: a 20px key cap.
fn kbd(
    content: impl IntoElement,
    background: gpui_kit::Hsla,
    color: gpui_kit::Hsla,
) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(20.))
        .min_w(px(20.))
        .px_1()
        .rounded(px(4.))
        .bg(background)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(content)
}

/// `CommandPaletteMetaDot`.
fn meta_dot(theme: &Theme) -> gpui_kit::Div {
    div()
        .flex_none()
        .text_color(theme.muted_foreground.opacity(0.5))
        .child("·")
}

impl Palette {
    fn detail(&self, item: &Item, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let meta = theme.muted_foreground.opacity(0.7);
        match &item.detail {
            Detail::Thread {
                project,
                project_title,
                branch,
                worktree,
                provider,
                current,
            } => {
                let session = self.session.read(cx);
                let project_shell = project.as_ref().and_then(|id| {
                    session
                        .shell
                        .projects
                        .iter()
                        .find(|project| &project.id == id)
                });
                let mut parts: Vec<AnyElement> = Vec::new();
                parts.push(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap_1()
                        .when_some(project_title.clone(), |row, title| {
                            row.child(project_icon(project_shell, &title, px(12.), theme))
                                .child(div().min_w_0().truncate().child(title))
                                .child(meta_dot(theme))
                        })
                        .child(div().flex_none().child(LOCATION))
                        .into_any_element(),
                );
                if let Some(branch) = branch.clone() {
                    parts.push(meta_dot(theme).into_any_element());
                    parts.push(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap_1()
                            .child(icon(
                                if *worktree { "folder-git-2" } else { "folder" },
                                px(12.),
                                meta,
                            ))
                            .child(div().min_w_0().truncate().child(branch))
                            .into_any_element(),
                    );
                }
                parts.push(meta_dot(theme).into_any_element());
                parts.push(
                    div()
                        .flex_none()
                        .opacity(0.7)
                        .child(provider_icon(provider, session, px(12.), theme))
                        .into_any_element(),
                );
                if *current {
                    parts.push(meta_dot(theme).into_any_element());
                    parts.push(div().flex_none().child("Current thread").into_any_element());
                }
                Some(
                    div()
                        .flex()
                        .flex_none()
                        .max_w(relative(0.45))
                        .min_w_0()
                        .overflow_hidden()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .text_color(meta)
                        .children(parts)
                        .into_any_element(),
                )
            }
            _ => None,
        }
    }

    fn row(
        &self,
        item: &Item,
        index: usize,
        active: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let meta = theme.muted_foreground.opacity(0.7);
        let item_icon = match &item.icon {
            ItemIcon::Lucide(name) => {
                icon(name, px(16.), theme.muted_foreground).into_any_element()
            }
            ItemIcon::Project(id) => {
                let session = self.session.read(cx);
                let project = session
                    .shell
                    .projects
                    .iter()
                    .find(|project| &project.id == id);
                project_icon(project, &item.title, px(16.), theme)
            }
        };
        let title: AnyElement = match &item.bold {
            Some(range) => StyledText::new(item.title.clone())
                .with_highlights(vec![(
                    range.clone(),
                    HighlightStyle {
                        font_weight: Some(FontWeight::SEMIBOLD),
                        ..Default::default()
                    },
                )])
                .into_any_element(),
            None => item.title.clone().into_any_element(),
        };
        let below = match &item.detail {
            Detail::Location { current, root } => Some(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(meta)
                    .when(*current, |row| {
                        row.child(div().flex_none().child("Current"))
                            .child(meta_dot(theme))
                    })
                    .child(div().flex_none().child(LOCATION))
                    .child(meta_dot(theme))
                    .child(div().flex_1().min_w_0().truncate().child(root.clone())),
            ),
            _ => None,
        };
        let key = item.key.clone();
        let run = item.clone();
        div()
            .id(("palette-item", index))
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .min_h(px(32.))
            .px_2()
            .py(px(6.))
            .rounded(RADIUS)
            .cursor_pointer()
            .when(active, |row| row.bg(theme.accent))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered && this.highlight.as_ref() != Some(&key) {
                    this.highlight = Some(key.clone());
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| this.run(run.clone(), window, cx)))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(px(20.))
                            .child(item_icon),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .min_w_0()
                                    .items_center()
                                    .gap(px(6.))
                                    .h(px(20.))
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(div().min_w_0().truncate().child(title))
                                    .children(self.detail(item, theme, cx)),
                            )
                            .children(below),
                    ),
            )
            .when(matches!(item.detail, Detail::Current), |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(meta)
                        .child("Current"),
                )
            })
            .when_some(item.timestamp.clone(), |row, stamp| {
                row.child(
                    div()
                        .flex_none()
                        .min_w(px(48.))
                        .flex()
                        .justify_end()
                        .text_xs()
                        .text_color(meta)
                        .child(stamp),
                )
            })
            .when_some(item.shortcut.clone(), |row, spec| {
                row.child(div().flex().flex_none().ml_auto().gap_1().children(
                    shortcut_keys(&spec).into_iter().map(|key| {
                        kbd(key, theme.foreground.opacity(0.07), theme.muted_foreground)
                    }),
                ))
            })
            .when(item.submenu, |row| {
                row.child(div().flex_none().ml_auto().mr(px(-2.)).child(icon(
                    "chevron-right",
                    px(16.),
                    meta,
                )))
            })
            .into_any_element()
    }

    fn footer(&self, theme: &Theme) -> impl IntoElement + use<> {
        let key_bg = theme.foreground.opacity(0.08);
        let hint = |keys: Vec<AnyElement>, label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .children(keys)
                .child(label)
        };
        let text_key =
            |label: &'static str| kbd(label, key_bg, theme.foreground).into_any_element();
        let arrow = |name: &'static str| {
            kbd(
                icon(name, px(12.), theme.foreground),
                key_bg,
                theme.foreground,
            )
            .into_any_element()
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_2()
            .px_4()
            .py(px(10.))
            .border_t_1()
            .border_color(theme.foreground.opacity(0.07))
            .bg(theme.foreground.opacity(0.025))
            .rounded_b(RADIUS_2XL - px(1.))
            .text_sm()
            .line_height(px(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(hint(
                        vec![arrow("arrow-up"), arrow("arrow-down")],
                        "Navigate",
                    ))
                    .child(hint(vec![text_key("Enter")], "Select"))
                    .when(self.view != View::Root, |row| {
                        row.child(hint(vec![text_key("Backspace")], "Back"))
                    })
                    .child(hint(vec![text_key("Esc")], "Close")),
            )
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let (groups, actions_only) = self.groups(cx);
        let items: Vec<Item> = groups
            .iter()
            .flat_map(|group| group.items.clone())
            .collect();
        let active = self.highlighted_index(&items);
        let viewport = window.viewport_size().height;
        // `sm:pt-[max(min(25vh,calc(90vh-26.25rem)),10vh)]`.
        let top = (viewport * 0.25)
            .min(viewport * 0.9 - px(DIALOG_MAX_HEIGHT))
            .max(viewport * 0.1)
            .max(px(16.));
        let dark = theme.is_dark();
        let backdrop = theme.background.opacity(if dark { 0.64 } else { 0.6 });
        let border = if dark {
            gpui_kit::white().opacity(0.08)
        } else {
            theme.foreground.opacity(0.1)
        };
        let shadows = if dark {
            vec![
                BoxShadow {
                    color: gpui_kit::white().opacity(0.04),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(0.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: gpui_kit::black().opacity(0.9),
                    offset: point(px(0.), px(24.)),
                    blur_radius: px(72.),
                    spread_radius: px(-20.),
                    inset: false,
                },
            ]
        } else {
            vec![BoxShadow {
                color: gpui_kit::black().opacity(0.65),
                offset: point(px(0.), px(24.)),
                blur_radius: px(64.),
                spread_radius: px(-24.),
                inset: false,
            }]
        };

        let mut rows: Vec<AnyElement> = Vec::new();
        let mut index = 0;
        for (group_index, group) in groups.iter().enumerate() {
            rows.push(
                div()
                    .flex_none()
                    .when(group_index > 0, |label| label.pt(px(6.)))
                    .child(
                        div()
                            .h(px(28.))
                            .px_2()
                            .py(px(6.))
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(group.label),
                    )
                    .into_any_element(),
            );
            for item in &group.items {
                rows.push(self.row(item, index, active == Some(index), &theme, cx));
                index += 1;
            }
        }
        let empty = if actions_only {
            "No matching actions."
        } else {
            "No matching commands, projects, or threads."
        };
        let search_icon = if self.view == View::Root {
            icon("search", px(16.), theme.icon_muted).into_any_element()
        } else {
            div()
                .id("palette-back")
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| this.set_view(View::Root, window, cx)))
                .child(icon("arrow-left", px(16.), theme.icon_muted))
                .into_any_element()
        };

        div()
            .id("command-palette")
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .px_4()
            .pt(top)
            .pb(viewport * 0.1)
            .bg(backdrop)
            .when(!self.leaving, |backdrop| {
                backdrop.occlude().on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(|_, _, _, cx| {
                        cx.emit(PaletteEvent::Close {
                            focus_composer: false,
                        });
                    }),
                )
            })
            .child(
                div()
                    .id("command-palette-popup")
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(px(576.))
                    .max_h(px(DIALOG_MAX_HEIGHT))
                    .rounded(RADIUS_2XL)
                    .border_1()
                    .border_color(border)
                    // `dialog-glass` is background/80 over a 12px blur of the dimmed page, which is
                    // the background again; GPUI has no backdrop blur and paints shadows under
                    // translucent fills, so the surface is drawn opaque.
                    .bg(theme.background)
                    .shadow(shadows)
                    .text_color(theme.foreground)
                    .when(!self.leaving, |popup| {
                        popup.on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                    })
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.on_key(event, window, cx);
                    }))
                    .child(
                        div().flex_none().px_2().py(px(6.)).child(
                            div()
                                .relative()
                                .h(px(34.))
                                .pl(px(32.))
                                .child(
                                    div()
                                        .absolute()
                                        .left(px(10.))
                                        .top(px(9.))
                                        .child(search_icon),
                                )
                                .child(
                                    Input::new(&self.input)
                                        .appearance(false)
                                        .px_0()
                                        .h(px(34.))
                                        .text_sm(),
                                ),
                        ),
                    )
                    .child(if rows.is_empty() {
                        div()
                            .flex_none()
                            .py_10()
                            .text_center()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(theme.muted_foreground)
                            .child(empty)
                            .into_any_element()
                    } else {
                        div()
                            .id("command-palette-list")
                            .flex()
                            .flex_col()
                            .flex_initial()
                            .min_h_0()
                            .max_h(px(448.).min(viewport * 0.7))
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .px_2()
                            .py_2()
                            .rounded_t(px(12.))
                            .children(rows)
                            .into_any_element()
                    })
                    .child(self.footer(&theme)),
            )
            .with_animation(
                if self.leaving {
                    "command-palette-leave"
                } else {
                    "command-palette-enter"
                },
                // Tailwind `ease-in-out`.
                Animation::new(MOTION).with_easing(crate::toast::cubic_bezier(0.4, 0., 0.2, 1.)),
                {
                    let leaving = self.leaving;
                    move |palette, delta| palette.opacity(if leaving { 1. - delta } else { delta })
                },
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, terms: &[&str]) -> Item {
        Item {
            key: title.into(),
            icon: ItemIcon::Lucide("x"),
            title: title.to_owned().into(),
            bold: None,
            terms: terms.iter().map(|term| (*term).to_owned()).collect(),
            detail: Detail::None,
            timestamp: None,
            shortcut: None,
            submenu: false,
            secondary: false,
            act: Act::Open(View::Root),
        }
    }

    #[test]
    fn scores_word_starts_above_inner_matches() {
        let new_thread = item("New thread in demo", &["New thread in demo", "new thread"]);
        assert!(score(&new_thread, "new th").is_some());
        assert!(score(&new_thread, "zzz").is_none());
        let start = score(&item("Change appearance", &["Change appearance"]), "app").unwrap();
        let inner = score(&item("Unwrapped", &["Unwrapped"]), "app").unwrap();
        assert!(start > inner);
    }

    #[test]
    fn labels_shortcuts_per_key() {
        if !cfg!(target_os = "macos") {
            assert_eq!(shortcut_keys("mod+shift+n"), ["Ctrl", "Shift", "N"]);
        }
    }
}
