//! The thread terminal drawer (`ThreadTerminalDrawer.tsx`, `terminalUiStateStore.ts`,
//! `useThreadTerminalActions.ts`): per-thread tabs grouped into splits, the floating action group
//! or the tab sidebar, the resize handle, and the `terminal.*` lifecycle.

use std::collections::{HashMap, HashSet};

use gpui_kit::Focusable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, DispatchPhase, Entity, EventEmitter, InteractiveElement,
    IntoElement, KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task,
    Window, actions, div, px,
};
use serde_json::Value;
use t3_client::StreamEvent;
use t3_client::t3_protocol::common::ThreadId;

use super::connection::{self, TerminalKey};
use super::pane::{PaneActivated, PaneEnded, TerminalPane};
use crate::bridge::{self, Pump};
use crate::session::{Selection, Session};
use crate::ui::{icon, theme, tip};

actions!(
    terminal,
    [
        ToggleTerminal,
        SplitTerminal,
        SplitTerminalVertical,
        NewTerminal,
        CloseTerminal,
        PreviousTerminal,
        NextTerminal
    ]
);

/// `DEFAULT_THREAD_TERMINAL_HEIGHT` and the drawer's minimum.
const DEFAULT_HEIGHT: f32 = 280.;
const MIN_HEIGHT: f32 = 180.;
/// `MAX_TERMINALS_PER_GROUP`.
const MAX_PER_GROUP: usize = 4;

/// `packages/shared/src/keybindings.ts` defaults for the terminal commands.
pub fn bind_keys(cx: &mut App) {
    let mac = cfg!(target_os = "macos");
    let pick = |mac_key: &'static str, other: &'static str| if mac { mac_key } else { other };
    let mut bindings = vec![
        KeyBinding::new(pick("cmd-j", "ctrl-j"), ToggleTerminal, None),
        KeyBinding::new(pick("cmd-d", "ctrl-d"), SplitTerminal, Some("Terminal")),
        KeyBinding::new(
            pick("cmd-shift-d", "ctrl-shift-d"),
            SplitTerminalVertical,
            Some("Terminal"),
        ),
        KeyBinding::new(pick("cmd-n", "ctrl-n"), NewTerminal, Some("Terminal")),
        KeyBinding::new(pick("cmd-w", "ctrl-w"), CloseTerminal, Some("Terminal")),
    ];
    if cfg!(target_os = "macos") {
        bindings.push(KeyBinding::new(
            "cmd-shift-[",
            PreviousTerminal,
            Some("Terminal"),
        ));
        bindings.push(KeyBinding::new(
            "cmd-shift-]",
            NextTerminal,
            Some("Terminal"),
        ));
    } else {
        bindings.push(KeyBinding::new(
            "ctrl-alt-[",
            PreviousTerminal,
            Some("Terminal"),
        ));
        bindings.push(KeyBinding::new(
            "ctrl-alt-]",
            NextTerminal,
            Some("Terminal"),
        ));
    }
    cx.bind_keys(bindings);
}

/// The label a shortcut shows in tooltips (`Ctrl+J` here, `⌘J` on macOS).
pub fn shortcut_label(keys: &str) -> String {
    if cfg!(target_os = "macos") {
        keys.replace("Mod+", "⌘").replace("Shift+", "⇧")
    } else {
        keys.replace("Mod", "Ctrl")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    Horizontal,
    Vertical,
}

#[derive(Clone, Debug)]
struct Group {
    id: String,
    terminals: Vec<String>,
    split: Split,
}

/// One thread's drawer (`ThreadTerminalUiState`).
#[derive(Clone, Debug)]
struct ThreadTerminals {
    open: bool,
    height: f32,
    groups: Vec<Group>,
    active: String,
}

impl Default for ThreadTerminals {
    fn default() -> Self {
        Self {
            open: false,
            height: DEFAULT_HEIGHT,
            groups: Vec::new(),
            active: String::new(),
        }
    }
}

impl ThreadTerminals {
    fn ids(&self) -> impl Iterator<Item = &String> {
        self.groups.iter().flat_map(|group| group.terminals.iter())
    }

    fn contains(&self, id: &str) -> bool {
        self.ids().any(|existing| existing == id)
    }

    fn count(&self) -> usize {
        self.ids().count()
    }

    fn active_group(&self) -> Option<usize> {
        self.groups
            .iter()
            .position(|group| group.terminals.contains(&self.active))
    }

    /// `nextTerminalId`: the lowest free `term-N`.
    fn next_id(&self) -> String {
        (1..)
            .map(|n| format!("term-{n}"))
            .find(|id| !self.contains(id))
            .unwrap_or_default()
    }

    fn group_id_for(&self, terminal_id: &str) -> String {
        let base = format!("group-{terminal_id}");
        if !self.groups.iter().any(|group| group.id == base) {
            return base;
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|id| !self.groups.iter().any(|group| &group.id == id))
            .unwrap_or(base)
    }

    fn add_group(&mut self, terminal_id: String) {
        let id = self.group_id_for(&terminal_id);
        self.groups.push(Group {
            id,
            terminals: vec![terminal_id.clone()],
            split: Split::Horizontal,
        });
        self.active = terminal_id;
        self.open = true;
    }

    fn split(&mut self, terminal_id: String, split: Split) -> bool {
        let Some(index) = self.active_group() else {
            self.add_group(terminal_id);
            return true;
        };
        let group = &mut self.groups[index];
        if group.terminals.len() >= MAX_PER_GROUP {
            return false;
        }
        let at = group
            .terminals
            .iter()
            .position(|id| *id == self.active)
            .map_or(group.terminals.len(), |i| i + 1);
        group.terminals.insert(at, terminal_id.clone());
        group.split = split;
        self.active = terminal_id;
        self.open = true;
        true
    }

    /// Removes a terminal; the next in its group, else the previous, else a neighbour takes over.
    fn remove(&mut self, terminal_id: &str) {
        let order: Vec<String> = self.ids().cloned().collect();
        let Some(group_index) = self
            .groups
            .iter()
            .position(|group| group.terminals.iter().any(|id| id == terminal_id))
        else {
            return;
        };
        let group = &mut self.groups[group_index];
        let position = group
            .terminals
            .iter()
            .position(|id| id == terminal_id)
            .unwrap_or(0);
        group.terminals.remove(position);
        let in_group = group
            .terminals
            .get(position)
            .or_else(|| position.checked_sub(1).and_then(|p| group.terminals.get(p)))
            .cloned();
        if group.terminals.is_empty() {
            self.groups.remove(group_index);
        }
        if self.active == terminal_id {
            let overall = order.iter().position(|id| id == terminal_id).unwrap_or(0);
            self.active = in_group
                .or_else(|| order.get(overall + 1).cloned())
                .or_else(|| overall.checked_sub(1).and_then(|p| order.get(p).cloned()))
                .unwrap_or_default();
        }
        if self.groups.is_empty() {
            // Closing the last terminal resets the thread's drawer.
            *self = Self::default();
        }
    }

    /// `reconcileThreadTerminalSessionIds`: server terminals this drawer has no tab for are
    /// appended, each as its own group, without opening the drawer or moving focus.
    fn adopt(&mut self, server_ids: impl IntoIterator<Item = String>) {
        for id in server_ids {
            if self.contains(&id) {
                continue;
            }
            let group = self.group_id_for(&id);
            self.groups.push(Group {
                id: group,
                terminals: vec![id.clone()],
                split: Split::Horizontal,
            });
            if self.active.is_empty() {
                self.active = id;
            }
        }
    }

    fn cycle(&self, forward: bool) -> Option<String> {
        let order: Vec<&String> = self.ids().collect();
        let at = order.iter().position(|id| **id == self.active)?;
        let next = if forward {
            (at + 1) % order.len()
        } else {
            (at + order.len() - 1) % order.len()
        };
        order.get(next).map(|id| (*id).clone())
    }
}

/// `subscribeTerminalMetadata` rows: the server's label and whether a child process runs.
#[derive(Clone, Debug, Default)]
struct Summary {
    label: String,
    running_subprocess: bool,
    /// Arrival order, so tabs adopted from the server keep the server's order.
    seq: u64,
}

/// `getTerminalLabel`: `term-N` is "Terminal N".
pub fn terminal_label(terminal_id: &str) -> String {
    let lower = terminal_id.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("terminal-")
        .or_else(|| lower.strip_prefix("term-"));
    if let Some(rest) = rest {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let tail = &rest[digits.len()..];
        if !digits.is_empty() && (tail.is_empty() || tail.len() == 37 && tail.starts_with('-')) {
            return format!("Terminal {digits}");
        }
    }
    terminal_id.to_owned()
}

/// Asks the workspace to confirm a destructive close.
pub struct ConfirmClose {
    pub label: String,
    pub thread_id: ThreadId,
    pub terminal_id: String,
}

pub struct TerminalDrawer {
    session: Entity<Session>,
    threads: HashMap<ThreadId, ThreadTerminals>,
    /// The open thread's attached panes; switching threads detaches them.
    panes: HashMap<String, (Entity<TerminalPane>, [Subscription; 2])>,
    pane_thread: Option<ThreadId>,
    metadata: HashMap<(String, String), Summary>,
    metadata_seq: u64,
    /// Terminals closed here, which a lagging metadata row must not bring back as tabs.
    suppressed: HashMap<ThreadId, HashSet<String>>,
    metadata_stream: Option<(Pump, Task<()>)>,
    /// A drag of the top edge: the pointer's start y and the start height.
    drag: Option<(f32, f32)>,
    drag_height: Option<f32>,
}

impl EventEmitter<ConfirmClose> for TerminalDrawer {}

impl TerminalDrawer {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |this, _, cx| this.sync(cx)).detach();
        Self {
            session,
            threads: HashMap::new(),
            panes: HashMap::new(),
            pane_thread: None,
            metadata: HashMap::new(),
            metadata_seq: 0,
            suppressed: HashMap::new(),
            metadata_stream: None,
            drag: None,
            drag_height: None,
        }
    }

    fn thread_id(&self, cx: &App) -> Option<ThreadId> {
        match &self.session.read(cx).selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        }
    }

    pub fn is_open(&self, cx: &App) -> bool {
        self.thread_id(cx)
            .and_then(|id| self.threads.get(&id))
            .is_some_and(|state| state.open)
    }

    /// The drawer needs a thread with a project folder (`Terminal drawer is unavailable`).
    pub fn available(&self, cx: &App) -> bool {
        self.thread_id(cx).is_some() && self.launch_location(cx).is_some()
    }

    /// Follows the connection (metadata stream) and the selection (which panes are attached).
    fn sync(&mut self, cx: &mut Context<Self>) {
        let client = self.session.read(cx).client().cloned();
        match (&client, &self.metadata_stream) {
            (Some(client), None) => {
                if let Ok(subscription) =
                    client.stream::<Value>("subscribeTerminalMetadata", serde_json::json!({}))
                {
                    let (pump, mut rx) = bridge::pump(subscription);
                    let task = cx.spawn(async move |this, cx| {
                        while let Some(batch) = rx.recv().await {
                            let alive = this.update(cx, |this, cx| {
                                for event in batch {
                                    if let Ok(StreamEvent::Item(event)) = event {
                                        this.apply_metadata(&event);
                                    }
                                }
                                this.reconcile(cx);
                                cx.notify();
                            });
                            if alive.is_err() {
                                return;
                            }
                        }
                    });
                    self.metadata_stream = Some((pump, task));
                }
            }
            (None, Some(_)) => {
                self.metadata_stream = None;
                self.panes.clear();
                self.pane_thread = None;
            }
            _ => {}
        }
        let current = self.thread_id(cx);
        if current != self.pane_thread {
            self.panes.clear();
            self.pane_thread = current;
            self.reconcile(cx);
            cx.notify();
        }
    }

    /// Feeds the server's terminal list for the open thread into its tabs, as the web's
    /// `reconcileTerminalIds` does (closing tabs the server drops happens on `remove`).
    fn reconcile(&mut self, cx: &App) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        let suppressed = self.suppressed.get(&thread_id);
        let mut listed: Vec<(&String, u64)> = self
            .metadata
            .iter()
            .filter(|((thread, terminal), _)| {
                *thread == thread_id && !suppressed.is_some_and(|ids| ids.contains(terminal))
            })
            .map(|((_, terminal), summary)| (terminal, summary.seq))
            .collect();
        if listed.is_empty() {
            return;
        }
        listed.sort_by_key(|(_, seq)| *seq);
        let ids: Vec<String> = listed.into_iter().map(|(id, _)| id.clone()).collect();
        self.threads.entry(thread_id).or_default().adopt(ids);
    }

    fn unsuppress(&mut self, thread_id: &str, terminal_id: &str) {
        if let Some(ids) = self.suppressed.get_mut(thread_id) {
            ids.remove(terminal_id);
        }
    }

    fn apply_metadata(&mut self, event: &Value) {
        let mut seq = self.metadata_seq;
        let mut summary = |terminal: &Value| {
            seq += 1;
            let key = (
                terminal["threadId"].as_str().unwrap_or_default().to_owned(),
                terminal["terminalId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            let value = Summary {
                label: terminal["label"].as_str().unwrap_or_default().to_owned(),
                running_subprocess: terminal["hasRunningSubprocess"].as_bool() == Some(true),
                seq,
            };
            (key, value)
        };
        match event["type"].as_str() {
            Some("snapshot") => {
                self.metadata = event["terminals"]
                    .as_array()
                    .map(|terminals| terminals.iter().map(summary).collect())
                    .unwrap_or_default();
            }
            Some("upsert") => {
                let (key, mut value) = summary(&event["terminal"]);
                if let Some(existing) = self.metadata.get(&key) {
                    value.seq = existing.seq;
                }
                self.metadata.insert(key, value);
            }
            Some("remove") => {
                let thread_id = event["threadId"].as_str().unwrap_or_default().to_owned();
                let terminal_id = event["terminalId"].as_str().unwrap_or_default().to_owned();
                self.metadata
                    .remove(&(thread_id.clone(), terminal_id.clone()));
                // A terminal the server no longer lists closes its tab.
                if let Some(state) = self.threads.get_mut(&thread_id) {
                    state.remove(&terminal_id);
                }
                if self.pane_thread.as_deref() == Some(thread_id.as_str()) {
                    self.panes.remove(&terminal_id);
                }
            }
            _ => {}
        }
        self.metadata_seq = seq;
    }

    /// The label a tab shows: the server's (a running program's name) once it differs from the
    /// idle "Terminal N", else "Terminal N".
    fn label(&self, thread_id: &str, terminal_id: &str) -> String {
        let fallback = terminal_label(terminal_id);
        match self
            .metadata
            .get(&(thread_id.to_owned(), terminal_id.to_owned()))
        {
            Some(summary)
                if !summary.label.is_empty()
                    && (summary.label != fallback || summary.running_subprocess) =>
            {
                summary.label.clone()
            }
            _ => fallback,
        }
    }

    /// The cwd and worktree a new terminal starts in: the thread's worktree, else its project.
    fn launch_location(&self, cx: &App) -> Option<(String, Option<String>)> {
        let session = self.session.read(cx);
        let thread_id = self.thread_id(cx)?;
        let shell = session.shell.threads.get(&thread_id);
        let worktree = shell.and_then(|thread| thread.worktree_path.clone());
        let project_root = shell.and_then(|thread| session.project_root(&thread.project_id));
        let cwd = worktree.clone().or(project_root)?;
        Some((cwd, worktree))
    }

    fn state_mut(&mut self, cx: &App) -> Option<(ThreadId, &mut ThreadTerminals)> {
        let id = self.thread_id(cx)?;
        let state = self.threads.entry(id.clone()).or_default();
        Some((id, state))
    }

    /// `terminal.toggle`: opens (reusing a server terminal, or starting one) or closes.
    pub fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.available(cx) {
            return;
        }
        let Some((thread_id, state)) = self.state_mut(cx) else {
            return;
        };
        if state.open {
            state.open = false;
            cx.notify();
            return;
        }
        if state.groups.is_empty() {
            // Reuse a server terminal with a running program, else any listed one, else start one.
            let listed: Vec<(&(String, String), &Summary)> = self
                .metadata
                .iter()
                .filter(|((thread, _), _)| *thread == thread_id)
                .collect();
            let reuse = listed
                .iter()
                .find(|(_, summary)| summary.running_subprocess)
                .or_else(|| listed.first())
                .map(|((_, terminal), _)| terminal.clone());
            let state = self.threads.entry(thread_id).or_default();
            let id = reuse.unwrap_or_else(|| state.next_id());
            state.add_group(id);
        } else {
            state.open = true;
        }
        cx.notify();
        self.focus_active(window, cx);
    }

    pub fn new_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, state)) = self.state_mut(cx) else {
            return;
        };
        let id = state.next_id();
        state.add_group(id.clone());
        let thread_id = self.thread_id(cx).unwrap_or_default();
        self.unsuppress(&thread_id, &id);
        cx.notify();
        self.focus_active(window, cx);
    }

    pub fn split(&mut self, split: Split, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, state)) = self.state_mut(cx) else {
            return;
        };
        let id = state.next_id();
        if state.split(id.clone(), split) {
            let thread_id = self.thread_id(cx).unwrap_or_default();
            self.unsuppress(&thread_id, &id);
            cx.notify();
            self.focus_active(window, cx);
        }
    }

    pub fn cycle(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, state)) = self.state_mut(cx) else {
            return;
        };
        if let Some(next) = state.cycle(forward) {
            state.active = next;
            cx.notify();
            self.focus_active(window, cx);
        }
    }

    /// The close button, the tab's X and Mod+W: confirmed first (`confirmTerminalClose`).
    pub fn request_close(&mut self, terminal_id: Option<String>, cx: &mut Context<Self>) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        let Some(state) = self.threads.get(&thread_id) else {
            return;
        };
        let terminal_id = terminal_id.unwrap_or_else(|| state.active.clone());
        if !state.contains(&terminal_id) {
            return;
        }
        let label = self.label(&thread_id, &terminal_id);
        cx.emit(ConfirmClose {
            label,
            thread_id,
            terminal_id,
        });
    }

    /// Closes a terminal: the tab goes, the server stops the shell and deletes its history.
    pub fn close(
        &mut self,
        thread_id: &str,
        terminal_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.threads.get_mut(thread_id) {
            state.remove(terminal_id);
        }
        self.suppressed
            .entry(thread_id.to_owned())
            .or_default()
            .insert(terminal_id.to_owned());
        if self.pane_thread.as_deref() == Some(thread_id) {
            self.panes.remove(terminal_id);
        }
        if let Some(client) = self.session.read(cx).client().cloned() {
            let key = TerminalKey {
                thread_id: thread_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
            };
            let request = bridge::spawn(connection::close(client, key));
            cx.background_executor()
                .spawn(async move {
                    request.await;
                })
                .detach();
        }
        cx.notify();
        self.focus_active(window, cx);
    }

    fn set_active(&mut self, terminal_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, state)) = self.state_mut(cx)
            && state.active != terminal_id
        {
            state.active = terminal_id;
            cx.notify();
        }
        self.focus_active(window, cx);
    }

    fn focus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        let Some(active) = self
            .threads
            .get(&thread_id)
            .map(|state| state.active.clone())
        else {
            return;
        };
        if let Some(pane) = self.pane(&thread_id, &active, window, cx) {
            let handle = pane.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    /// The pane for `terminal_id`, attaching it on first use.
    fn pane(
        &mut self,
        thread_id: &str,
        terminal_id: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalPane>> {
        if let Some((pane, _)) = self.panes.get(terminal_id) {
            return Some(pane.clone());
        }
        let client = self.session.read(cx).client().cloned()?;
        let (cwd, worktree) = self.launch_location(cx)?;
        let key = TerminalKey {
            thread_id: thread_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        let pane = cx.new(|cx| TerminalPane::new(client, key, cwd, worktree, cx));
        let ended = cx.subscribe_in(&pane, window, |_, pane, _: &PaneEnded, window, cx| {
            // The shell exited: the tab goes on the next tick, which also tells the server.
            let key = pane.read(cx).key.clone();
            cx.defer_in(window, move |this, window, cx| {
                this.close(&key.thread_id, &key.terminal_id, window, cx);
            });
        });
        let activated = cx.subscribe(&pane, |this, pane, _: &PaneActivated, cx| {
            let id = pane.read(cx).key.terminal_id.clone();
            if let Some((_, state)) = this.state_mut(cx)
                && state.active != id
            {
                state.active = id;
                cx.notify();
            }
        });
        self.panes
            .insert(terminal_id.to_owned(), (pane.clone(), [ended, activated]));
        Some(pane)
    }

    /// Types into the active terminal (debug automation).
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub fn write_active(&mut self, data: String, cx: &mut Context<Self>) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        let active = self
            .threads
            .get(&thread_id)
            .map(|state| state.active.clone());
        if let Some((pane, _)) = active.and_then(|id| self.panes.get(&id)) {
            pane.read(cx).send(data);
        }
    }

    fn max_height(window: &Window) -> f32 {
        let viewport = f32::from(window.viewport_size().height);
        MIN_HEIGHT.max((viewport * 0.75).floor())
    }

    fn on_handle_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        let height = self
            .threads
            .get(&thread_id)
            .map_or(DEFAULT_HEIGHT, |state| state.height);
        self.drag = Some((f32::from(event.position.y), height));
        let _ = window;
        cx.notify();
    }

    fn action_button(
        id: &'static str,
        icon_name: &'static str,
        label: String,
        disabled: bool,
        sidebar: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let theme = theme(cx);
        let hover = if sidebar {
            theme.accent.opacity(0.7)
        } else {
            theme.accent
        };
        div()
            .id(id)
            .flex()
            .items_center()
            .when(sidebar, |button| button.h_full().px_1())
            .when(!sidebar, |button| button.p_1())
            .text_color(theme.foreground.opacity(0.9))
            .child(icon(icon_name, px(13.), theme.foreground.opacity(0.9)))
            .when(disabled, |button| button.opacity(0.64))
            .when(!disabled, |button| {
                button
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            })
            .tooltip(tip(label))
    }

    fn actions(&self, sidebar: bool, at_limit: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = theme(cx).clone();
        let suffix = |base: &str, keys: &str| format!("{base} ({})", shortcut_label(keys));
        let split_label = |base: &str, keys: &str| {
            if at_limit {
                format!("{base} (max {MAX_PER_GROUP} per group)")
            } else {
                suffix(base, keys)
            }
        };
        let buttons = [
            Self::action_button(
                "terminal-split",
                "square-split-horizontal",
                split_label("Split Terminal Horizontally", "Mod+D"),
                at_limit,
                sidebar,
                cx,
                |this, window, cx| this.split(Split::Horizontal, window, cx),
            ),
            Self::action_button(
                "terminal-split-vertical",
                "square-split-vertical",
                split_label("Split Terminal Vertically", "Mod+Shift+D"),
                at_limit,
                sidebar,
                cx,
                |this, window, cx| this.split(Split::Vertical, window, cx),
            ),
            Self::action_button(
                "terminal-new",
                "plus",
                suffix("New Terminal", "Mod+N"),
                false,
                sidebar,
                cx,
                Self::new_terminal,
            ),
            Self::action_button(
                "terminal-close",
                "trash-2",
                suffix("Close Terminal", "Mod+W"),
                false,
                sidebar,
                cx,
                |this, _, cx| this.request_close(None, cx),
            ),
        ];
        let mut out = Vec::new();
        for (index, button) in buttons.into_iter().enumerate() {
            if sidebar {
                out.push(
                    button
                        .when(index > 0, |button| {
                            button.border_l_1().border_color(theme.border.opacity(0.7))
                        })
                        .into_any_element(),
                );
            } else {
                if index > 0 {
                    out.push(
                        div()
                            .h(px(16.))
                            .w(px(1.))
                            .bg(theme.border.opacity(0.8))
                            .into_any_element(),
                    );
                }
                out.push(button.into_any_element());
            }
        }
        out
    }

    fn sidebar(
        &self,
        thread_id: &str,
        state: &ThreadTerminals,
        at_limit: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx).clone();
        let show_headers =
            state.groups.len() > 1 || state.groups.iter().any(|g| g.terminals.len() > 1);
        let mut list = div()
            .id("terminal-tabs")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_1()
            .py_1();
        for group in &state.groups {
            let is_active_group = group.terminals.contains(&state.active);
            let count = group.terminals.len();
            let (group_icon, group_label) = match (count > 1, group.split) {
                (false, _) => ("square", "Single"),
                (true, Split::Vertical) => ("square-split-vertical", "Stacked"),
                (true, Split::Horizontal) => ("square-split-horizontal", "Side by side"),
            };
            let target = if is_active_group {
                state.active.clone()
            } else {
                group.terminals.first().cloned().unwrap_or_default()
            };
            let mut column = div().pb_0p5();
            if show_headers {
                let fg = if is_active_group {
                    theme.foreground
                } else {
                    theme.muted_foreground
                };
                let hover_fg = theme.foreground;
                let hover_bg = theme.accent.opacity(0.4);
                column = column.child(
                    div()
                        .id(SharedString::from(format!("group-{}", group.id)))
                        .flex()
                        .h(px(22.))
                        .w_full()
                        .cursor_pointer()
                        .items_center()
                        .gap_1()
                        .rounded(px(4.))
                        .px_1p5()
                        .text_size(px(11.))
                        .text_color(fg)
                        .when(is_active_group, |row| row.bg(theme.accent.opacity(0.5)))
                        .when(!is_active_group, |row| {
                            row.hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                        })
                        .child(icon(group_icon, px(12.), fg))
                        .child(div().min_w_0().flex_1().truncate().child(group_label))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.muted_foreground.opacity(0.7))
                                .child(count.to_string()),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.set_active(target.clone(), window, cx);
                        })),
                );
            }
            let mut tabs = div().flex().flex_col().gap_0p5();
            for terminal_id in &group.terminals {
                let active = *terminal_id == state.active;
                let label = self.label(thread_id, terminal_id);
                let close_label = if active {
                    format!("Close {label} ({})", shortcut_label("Mod+W"))
                } else {
                    format!("Close {label}")
                };
                let fg = if active {
                    theme.foreground
                } else {
                    theme.muted_foreground
                };
                let hover_bg = theme.accent.opacity(0.6);
                let hover_fg = theme.foreground;
                let row_id = SharedString::from(format!("tab-{terminal_id}"));
                let group_name = SharedString::from(format!("tab-group-{terminal_id}"));
                let activate = terminal_id.clone();
                let close = terminal_id.clone();
                tabs = tabs.child(
                    div()
                        .id(row_id)
                        .group(group_name.clone())
                        .flex()
                        .h(px(24.))
                        .w_full()
                        .cursor_pointer()
                        .items_center()
                        .gap_0p5()
                        .rounded(px(6.))
                        .pl_1p5()
                        .text_xs()
                        .text_color(fg)
                        .when(active, |row| row.bg(theme.accent))
                        .when(!active, |row| {
                            row.hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                        })
                        // `PanelTabCloseButton`: the icon turns into an X on row hover.
                        .child(
                            div()
                                .id(SharedString::from(format!("close-{terminal_id}")))
                                .relative()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(16.))
                                .rounded(px(4.))
                                .hover(|style| style.bg(theme.muted))
                                .child(
                                    div()
                                        .group_hover(group_name.clone(), |style| style.invisible())
                                        .child(icon("square-terminal", px(12.), fg)),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .invisible()
                                        .group_hover(group_name, |style| style.visible())
                                        .child(icon("x", px(12.), fg)),
                                )
                                .tooltip(tip(close_label))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.request_close(Some(close.clone()), cx);
                                })),
                        )
                        .child(
                            div()
                                .flex()
                                .min_w_0()
                                .flex_1()
                                .items_center()
                                .gap_1()
                                .pr_2()
                                .child(div().truncate().child(label)),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.set_active(activate.clone(), window, cx);
                        })),
                );
            }
            column = column.child(tabs);
            list = list.child(column);
        }
        div()
            .flex()
            .flex_col()
            .w(px(144.))
            .min_w(px(144.))
            .border_1()
            .border_color(theme.border.opacity(0.7))
            .bg(theme.muted.opacity(0.1))
            .child(
                div()
                    .flex()
                    .h(px(22.))
                    .items_stretch()
                    .justify_end()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.7))
                    .child(
                        div()
                            .flex()
                            .h_full()
                            .items_stretch()
                            .children(self.actions(true, at_limit, cx)),
                    ),
            )
            .child(list)
            .into_any_element()
    }
}

impl Render for TerminalDrawer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(thread_id) = self.thread_id(cx) else {
            return div().into_any_element();
        };
        let Some(state) = self.threads.get(&thread_id).cloned() else {
            return div().into_any_element();
        };
        if !state.open {
            return div().into_any_element();
        }
        let theme = theme(cx).clone();
        let max = Self::max_height(window);
        let height = self
            .drag_height
            .unwrap_or(state.height)
            .clamp(MIN_HEIGHT, max);

        if self.drag.is_some() {
            let entity = cx.entity();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                entity.update(cx, |this, cx| {
                    if let Some((start_y, start_height)) = this.drag {
                        let next = (start_height + (start_y - f32::from(event.position.y)))
                            .clamp(MIN_HEIGHT, Self::max_height(window));
                        this.drag_height = Some(next);
                        cx.notify();
                    }
                });
            });
            let entity = cx.entity();
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                entity.update(cx, |this, cx| {
                    // Written once on release, and only when it moved.
                    if let (Some((_, start)), Some(next)) =
                        (this.drag.take(), this.drag_height.take())
                        && (next - start).abs() >= 0.5
                        && let Some((_, state)) = this.state_mut(cx)
                    {
                        state.height = next;
                    }
                    cx.notify();
                });
            });
        }

        let at_limit = state
            .active_group()
            .is_some_and(|index| state.groups[index].terminals.len() >= MAX_PER_GROUP);
        let has_sidebar = state.count() > 1;
        let group = state
            .active_group()
            .map(|index| state.groups[index].clone());
        let mut panes = div().flex().size_full().min_w_0().overflow_hidden();
        if let Some(group) = &group {
            let vertical = group.split == Split::Vertical;
            if vertical {
                panes = panes.flex_col();
            }
            for (index, terminal_id) in group.terminals.iter().enumerate() {
                let Some(pane) = self.pane(&thread_id, terminal_id, window, cx) else {
                    continue;
                };
                let border = if *terminal_id == state.active {
                    theme.border
                } else {
                    theme.border.opacity(0.7)
                };
                panes = panes.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .border_color(border)
                        .when(index > 0 && vertical, |cell| cell.border_t_1())
                        .when(index > 0 && !vertical, |cell| cell.border_l_1())
                        .child(pane),
                );
            }
        }

        div()
            .id("terminal-drawer")
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .min_w_0()
            .overflow_hidden()
            .h(px(height))
            .bg(theme.background)
            .border_t_1()
            .border_color(theme.border.opacity(0.8))
            .on_action(cx.listener(|this, _: &SplitTerminal, window, cx| {
                this.split(Split::Horizontal, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SplitTerminalVertical, window, cx| {
                this.split(Split::Vertical, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewTerminal, window, cx| {
                this.new_terminal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTerminal, _, cx| {
                this.request_close(None, cx);
            }))
            .on_action(cx.listener(|this, _: &PreviousTerminal, window, cx| {
                this.cycle(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextTerminal, window, cx| {
                this.cycle(true, window, cx);
            }))
            // The invisible 6px resize strip over the top border.
            .child(
                div()
                    .id("terminal-resize")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(6.))
                    .cursor_row_resize()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_handle_down)),
            )
            .child(
                div().min_h_0().w_full().flex_1().child(
                    div()
                        .flex()
                        .h_full()
                        .min_h_0()
                        .bg(theme.background)
                        .when(has_sidebar, |row| row.gap_1p5())
                        .child(div().min_w_0().flex_1().h_full().child(panes))
                        .when(has_sidebar, |row| {
                            row.child(self.sidebar(&thread_id, &state, at_limit, cx))
                        }),
                ),
            )
            // Painted last so it floats over the terminal (`z-20`).
            .when(!has_sidebar, |drawer| {
                drawer.child(
                    div().absolute().top(px(8.)).right(px(8.)).child(
                        div()
                            .flex()
                            .items_center()
                            .overflow_hidden()
                            .rounded(px(6.))
                            .border_1()
                            .border_color(theme.border.opacity(0.8))
                            .bg(theme.background)
                            .shadow_xs()
                            .children(self.actions(false, at_limit, cx)),
                    ),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_follow_terminal_labels_copy() {
        assert_eq!(terminal_label("term-1"), "Terminal 1");
        assert_eq!(terminal_label("terminal-12"), "Terminal 12");
        assert_eq!(
            terminal_label("term-3-0f8fad5b-d9cb-469f-a165-70867728950e"),
            "Terminal 3"
        );
        assert_eq!(terminal_label("build"), "build");
    }

    #[test]
    fn tabs_split_and_close_like_the_store() {
        let mut state = ThreadTerminals::default();
        state.add_group(state.next_id());
        assert_eq!(state.active, "term-1");
        assert!(state.split(state.next_id(), Split::Vertical));
        assert_eq!(state.active, "term-2");
        assert_eq!(state.groups[0].terminals, ["term-1", "term-2"]);
        assert!(state.split(state.next_id(), Split::Vertical));
        assert!(state.split(state.next_id(), Split::Vertical));
        assert!(
            !state.split(state.next_id(), Split::Vertical),
            "max 4 per group"
        );
        state.add_group(state.next_id());
        assert_eq!(state.groups.len(), 2);
        assert_eq!(state.cycle(true).as_deref(), Some("term-1"));
        state.active = "term-2".into();
        state.remove("term-2");
        assert_eq!(state.active, "term-3");
        for id in ["term-1", "term-3", "term-4", "term-5"] {
            state.remove(id);
        }
        assert!(
            !state.open && state.groups.is_empty(),
            "the last close resets the drawer"
        );
    }
}
