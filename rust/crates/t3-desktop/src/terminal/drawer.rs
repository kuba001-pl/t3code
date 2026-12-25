//! The thread terminal drawer (`ThreadTerminalDrawer.tsx`, `terminalUiStateStore.ts`,
//! `useThreadTerminalActions.ts`): per-thread tabs grouped into splits, the floating action group
//! or the tab sidebar, the resize handle, and the `terminal.*` lifecycle.
//!
//! It also owns the right panel's Terminal surfaces (`PersistentThreadTerminalPanel`): each is one
//! group of terminals drawn by the same code in panel mode, so a thread's panes live in one place.
//! The drawer's per-thread state is saved like the web's `t3code:terminal-state:v1`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::Focusable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, DispatchPhase, Entity, EventEmitter, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, actions,
    deferred, div, px, relative,
};
use serde_json::{Map, Value, json};
use t3_client::StreamEvent;
use t3_client::t3_protocol::commands::WorkspaceStrategy;
use t3_client::t3_protocol::common::ThreadId;

use super::connection::{self, TerminalKey};
use super::pane::{AddSelection, OpenPath, PaneActivated, PaneEnded, TerminalPane};
use crate::bridge::{self, Pump};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Selection, Session};
use crate::ui::{Tipped, icon, theme, tip_box};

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
/// `SCRIPT_TERMINAL_COLS` and `SCRIPT_TERMINAL_ROWS`.
const SCRIPT_SIZE: (u32, u32) = (120, 30);
/// Where the drawer state is saved (`t3code:terminal-state:v1`).
const STATE_KEY: &str = "terminalState";
/// base-ui's `openOnHover` delay for the action buttons' popovers.
const TIP_DELAY: Duration = Duration::from_millis(300);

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

#[derive(Clone, Debug, PartialEq)]
struct Group {
    id: String,
    terminals: Vec<String>,
    split: Split,
}

/// Which surface a set of terminals belongs to: the drawer or a right-panel Terminal tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    Drawer,
    Panel(SharedString),
}

/// One thread's drawer (`ThreadTerminalUiState`).
#[derive(Clone, Debug, PartialEq)]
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

    fn active_group(&self) -> Option<usize> {
        self.groups
            .iter()
            .position(|group| group.terminals.contains(&self.active))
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
    /// appended, each as its own group, without opening the drawer or moving focus; ones the
    /// server listed before (in the same manager's snapshots) and no longer lists close.
    fn reconcile(&mut self, server_ids: &[String], previous: &[String]) {
        for id in server_ids {
            if self.contains(id) {
                continue;
            }
            let group = self.group_id_for(id);
            self.groups.push(Group {
                id: group,
                terminals: vec![id.clone()],
                split: Split::Horizontal,
            });
            if self.active.is_empty() {
                self.active = id.clone();
            }
        }
        let active = self.active.clone();
        for id in previous {
            if *id != active && !server_ids.contains(id) {
                self.remove(id);
            }
        }
        if !server_ids.contains(&active) && previous.contains(&active) {
            self.remove(&active);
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

    /// The web's persisted shape (`ThreadTerminalUiState`).
    fn to_json(&self) -> Value {
        let ids: Vec<&String> = self.ids().collect();
        let active_group = self
            .active_group()
            .map(|index| self.groups[index].id.clone())
            .unwrap_or_default();
        json!({
            "terminalOpen": self.open,
            "terminalHeight": self.height,
            "terminalIds": ids,
            "activeTerminalId": self.active,
            "terminalGroups": self.groups.iter().map(|group| {
                let mut value = json!({"id": group.id, "terminalIds": group.terminals});
                if group.split == Split::Vertical {
                    value["splitDirection"] = json!("vertical");
                }
                value
            }).collect::<Vec<_>>(),
            "activeTerminalGroupId": active_group,
        })
    }

    /// `normalizeThreadTerminalUiState` over a saved value.
    fn from_json(value: &Value) -> Option<Self> {
        let ids: Vec<String> = value["terminalIds"]
            .as_array()?
            .iter()
            .filter_map(|id| id.as_str().map(str::trim).filter(|id| !id.is_empty()))
            .map(str::to_owned)
            .collect();
        let mut state = Self {
            open: value["terminalOpen"].as_bool().unwrap_or(false),
            height: value["terminalHeight"]
                .as_f64()
                .map_or(DEFAULT_HEIGHT, |height| height as f32),
            groups: Vec::new(),
            active: value["activeTerminalId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let mut assigned = HashSet::new();
        for group in value["terminalGroups"].as_array().into_iter().flatten() {
            let terminals: Vec<String> = group["terminalIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|id| ids.iter().any(|known| known == id) && assigned.insert(id.to_string()))
                .map(str::to_owned)
                .collect();
            if terminals.is_empty() {
                continue;
            }
            let id = group["id"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .map_or_else(|| state.group_id_for(&terminals[0]), str::to_owned);
            state.groups.push(Group {
                id,
                terminals,
                split: if group["splitDirection"] == "vertical" {
                    Split::Vertical
                } else {
                    Split::Horizontal
                },
            });
        }
        for id in ids {
            if !assigned.contains(&id) {
                let group = state.group_id_for(&id);
                state.groups.push(Group {
                    id: group,
                    terminals: vec![id],
                    split: Split::Horizontal,
                });
            }
        }
        if state.groups.is_empty() {
            return None;
        }
        if !state.contains(&state.active) {
            let first = state.ids().next().cloned().unwrap_or_default();
            state.active = first;
        }
        Some(state)
    }
}

/// A right-panel Terminal surface (`{ kind: "terminal", terminalIds, activeTerminalId }`).
#[derive(Clone, Debug)]
pub struct PanelTerminals {
    pub id: SharedString,
    terminals: Vec<String>,
    active: String,
    split: Split,
}

impl PanelTerminals {
    fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id.as_ref(),
            "terminalIds": self.terminals,
            "activeTerminalId": self.active,
        });
        if self.split == Split::Vertical {
            value["splitDirection"] = json!("vertical");
        }
        value
    }

    fn from_json(value: &Value) -> Option<Self> {
        let terminals: Vec<String> = value["terminalIds"]
            .as_array()?
            .iter()
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect();
        let active = value["activeTerminalId"]
            .as_str()
            .filter(|id| terminals.iter().any(|t| t == id))
            .or(terminals.first().map(String::as_str))?
            .to_owned();
        Some(Self {
            id: value["id"].as_str()?.to_owned().into(),
            active,
            split: if value["splitDirection"] == "vertical" {
                Split::Vertical
            } else {
                Split::Horizontal
            },
            terminals,
        })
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
            return tr!("Terminal {number}", number = digits);
        }
    }
    terminal_id.to_owned()
}

/// `terminalNumber`: the N of `term-N` (and `term-N-<uuid>`).
fn terminal_number(terminal_id: &str) -> Option<u32> {
    let rest = terminal_id.strip_prefix("term-")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Where a shell starts (`TerminalLaunchLocation`) and the environment it gets.
pub struct Launch {
    pub cwd: String,
    pub worktree: Option<String>,
    project_root: Option<String>,
}

impl Launch {
    /// `projectScriptRuntimeEnv`.
    pub fn env(&self) -> Value {
        let mut env = Map::new();
        if let Some(root) = &self.project_root {
            env.insert("T3CODE_PROJECT_ROOT".into(), json!(root));
        }
        if let Some(worktree) = &self.worktree {
            env.insert("T3CODE_WORKTREE_PATH".into(), json!(worktree));
        }
        Value::Object(env)
    }
}

/// What a confirmed close stops.
#[derive(Clone, Debug)]
pub enum CloseTarget {
    Terminal(String),
    /// Whole right-panel Terminal tabs.
    Surfaces(Vec<SharedString>),
}

/// Asks the workspace to confirm a destructive close (`confirmTerminalClose`).
pub struct ConfirmClose {
    pub labels: Vec<String>,
    pub thread_id: ThreadId,
    pub target: CloseTarget,
}

/// Right-panel Terminal tabs that came or went.
pub enum PanelChange {
    Opened(SharedString),
    Emptied(SharedString),
    /// The tabs of a [`TerminalDrawer::request_close_surfaces`] may go.
    Confirmed,
}

/// "Add to chat" on a terminal selection (`TerminalContextSelection`).
pub struct AddTerminalContext {
    pub terminal_id: String,
    pub terminal_label: String,
    pub line_start: usize,
    pub line_end: usize,
    pub text: String,
}

pub struct TerminalDrawer {
    session: Entity<Session>,
    threads: HashMap<ThreadId, ThreadTerminals>,
    panels: HashMap<ThreadId, Vec<PanelTerminals>>,
    /// The open thread's attached panes; switching threads detaches them.
    panes: HashMap<String, (Entity<TerminalPane>, [Subscription; 4])>,
    pane_thread: Option<ThreadId>,
    metadata: HashMap<(String, String), Summary>,
    metadata_seq: u64,
    /// The terminal manager the last snapshot came from (`snapshotId`).
    manager_id: Option<String>,
    /// Per thread, the ids the server listed last and the manager that listed them.
    observations: HashMap<ThreadId, (Vec<String>, String)>,
    /// The same for panel terminals (`terminalObservationsByThreadKey` of the right panel).
    panel_observations: HashMap<ThreadId, (Vec<String>, String)>,
    /// Terminals closed here, which a lagging metadata row must not bring back as tabs.
    suppressed: HashMap<ThreadId, HashSet<String>>,
    metadata_stream: Option<(Pump, Task<()>)>,
    /// A drag of the top edge: the pointer's start y and the start height.
    drag: Option<(f32, f32)>,
    slide: crate::motion::Slide<ThreadId>,
    drag_height: Option<f32>,
    /// The action button whose popover shows (after [`TIP_DELAY`]), and whether it shows yet.
    tip: Option<(SharedString, bool)>,
    _tip_task: Option<Task<()>>,
    /// The state last written, so unchanged state is not written again.
    saved: Value,
}

impl EventEmitter<ConfirmClose> for TerminalDrawer {}
impl EventEmitter<PanelChange> for TerminalDrawer {}
impl EventEmitter<AddTerminalContext> for TerminalDrawer {}

impl TerminalDrawer {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |this, _, cx| this.sync(cx)).detach();
        let saved = crate::settings::store::client_value(STATE_KEY, cx);
        let threads = saved["terminalUiStateByThreadKey"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(thread, value)| {
                Some((thread.clone(), ThreadTerminals::from_json(value)?))
            })
            .collect();
        let observations = |key: &str| -> HashMap<ThreadId, (Vec<String>, String)> {
            saved[key]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(thread, value)| {
                    let ids = value["ids"]
                        .as_array()?
                        .iter()
                        .filter_map(|id| id.as_str().map(str::to_owned))
                        .collect();
                    Some((
                        thread.clone(),
                        (ids, value["snapshotId"].as_str()?.to_owned()),
                    ))
                })
                .collect()
        };
        let panel_observations = observations("panelObservationsByThreadKey");
        let observations = observations("serverObservationsByThreadKey");
        let panels = saved["panelSurfacesByThreadKey"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(thread, surfaces)| {
                let surfaces = surfaces
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(PanelTerminals::from_json)
                    .collect();
                (thread.clone(), surfaces)
            })
            .collect();
        Self {
            session,
            threads,
            panels,
            panel_observations,
            panes: HashMap::new(),
            pane_thread: None,
            metadata: HashMap::new(),
            metadata_seq: 0,
            manager_id: None,
            observations,
            suppressed: HashMap::new(),
            metadata_stream: None,
            drag: None,
            slide: crate::motion::Slide::default(),
            drag_height: None,
            tip: None,
            _tip_task: None,
            saved,
        }
    }

    /// Writes the drawer state when it changed (`persist` with `partialize`): default states
    /// are left out, as the web's store drops them.
    fn persist(&mut self, cx: &mut App) {
        let default = ThreadTerminals::default();
        let mut states = Map::new();
        for (thread, state) in &self.threads {
            if *state != default {
                states.insert(thread.clone(), state.to_json());
            }
        }
        let observed = |observations: &HashMap<ThreadId, (Vec<String>, String)>| {
            observations
                .iter()
                .map(|(thread, (ids, snapshot))| {
                    (thread.clone(), json!({"ids": ids, "snapshotId": snapshot}))
                })
                .collect::<Map<_, _>>()
        };
        let panels: Map<_, _> = self
            .panels
            .iter()
            .filter(|(_, surfaces)| !surfaces.is_empty())
            .map(|(thread, surfaces)| {
                let surfaces = surfaces.iter().map(PanelTerminals::to_json).collect();
                (thread.clone(), Value::Array(surfaces))
            })
            .collect();
        let value = json!({
            "terminalUiStateByThreadKey": states,
            "serverObservationsByThreadKey": observed(&self.observations),
            "panelSurfacesByThreadKey": panels,
            "panelObservationsByThreadKey": observed(&self.panel_observations),
        });
        if value != self.saved {
            self.saved = value.clone();
            crate::settings::store::set_client(vec![(STATE_KEY.into(), value)], cx);
        }
    }

    fn thread_id(&self, cx: &App) -> Option<ThreadId> {
        self.session.read(cx).surface_thread_id()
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

    /// Without `terminal:operate` the terminals on the machine can only be watched.
    pub fn is_read_only(&self, cx: &App) -> bool {
        self.session.read(cx).grants.deny("terminal:operate")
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
                                        this.apply_metadata(&event, cx);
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

    fn panel_ids(&self, thread_id: &str) -> HashSet<String> {
        self.panels
            .get(thread_id)
            .into_iter()
            .flatten()
            .flat_map(|surface| surface.terminals.iter().cloned())
            .collect()
    }

    /// Feeds the server's terminal list for the open thread into its tabs, as the web's
    /// `reconcileTerminalIds` does. Panel terminals are not the drawer's.
    fn reconcile(&mut self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        let Some(manager) = self.manager_id.clone() else {
            return;
        };
        let suppressed = self.suppressed.get(&thread_id).cloned().unwrap_or_default();
        let panel = self.panel_ids(&thread_id);
        let mut listed: Vec<(&String, u64)> = self
            .metadata
            .iter()
            .filter(|((thread, terminal), _)| *thread == thread_id && !panel.contains(terminal))
            .map(|((_, terminal), summary)| (terminal, summary.seq))
            .collect();
        listed.sort_by_key(|(_, seq)| *seq);
        let server_ids: Vec<String> = listed.into_iter().map(|(id, _)| id.clone()).collect();
        let previous = match self.observations.get(&thread_id) {
            Some((ids, snapshot)) if *snapshot == manager => ids.clone(),
            _ => Vec::new(),
        };
        let unsuppressed: Vec<String> = server_ids
            .iter()
            .filter(|id| !suppressed.contains(*id))
            .cloned()
            .collect();
        let state = self.threads.entry(thread_id.clone()).or_default();
        state.reconcile(&unsuppressed, &previous);
        let mut observed = server_ids;
        observed.sort();
        if observed.is_empty() {
            self.observations.remove(&thread_id);
        } else {
            self.observations
                .insert(thread_id.clone(), (observed, manager.clone()));
        }
        // `reconcileTerminalSurfaces`: a panel terminal the same manager listed before and no
        // longer lists has exited; a different manager may still be reattaching old sessions.
        let listed: HashSet<String> = self
            .metadata
            .keys()
            .filter(|(thread, _)| *thread == thread_id)
            .map(|(_, terminal)| terminal.clone())
            .collect();
        if let Some((ids, snapshot)) = self.panel_observations.get(&thread_id).cloned()
            && snapshot == manager
        {
            for id in ids.iter().filter(|id| !listed.contains(*id)) {
                self.remove_from_panel(&thread_id, id, cx);
            }
        }
        let mut observed: Vec<String> = self
            .panel_ids(&thread_id)
            .into_iter()
            .filter(|id| listed.contains(id))
            .collect();
        observed.sort();
        if observed.is_empty() {
            self.panel_observations.remove(&thread_id);
        } else {
            self.panel_observations
                .insert(thread_id, (observed, manager));
        }
        self.persist(cx);
    }

    fn unsuppress(&mut self, thread_id: &str, terminal_id: &str) {
        if let Some(ids) = self.suppressed.get_mut(thread_id) {
            ids.remove(terminal_id);
        }
    }

    fn apply_metadata(&mut self, event: &Value, cx: &mut Context<Self>) {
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
                if let Some(manager) = event["managerId"].as_str() {
                    self.manager_id = Some(manager.to_owned());
                }
            }
            Some("upsert") => {
                // An upsert moves the row to the end, as `applyTerminalMetadataStreamEvent` does.
                let (key, value) = summary(&event["terminal"]);
                self.metadata.insert(key, value);
            }
            Some("remove") => {
                let thread_id = event["threadId"].as_str().unwrap_or_default().to_owned();
                let terminal_id = event["terminalId"].as_str().unwrap_or_default().to_owned();
                self.metadata
                    .remove(&(thread_id.clone(), terminal_id.clone()));
                // A terminal the server no longer lists closes its tab
                // (`RightPanelTerminalReconciler` for panel tabs).
                if let Some(state) = self.threads.get_mut(&thread_id) {
                    state.remove(&terminal_id);
                }
                self.remove_from_panel(&thread_id, &terminal_id, cx);
                if self.pane_thread.as_deref() == Some(thread_id.as_str()) {
                    self.panes.remove(&terminal_id);
                }
            }
            _ => {}
        }
        self.metadata_seq = seq;
        let mut running: Vec<_> = (self.metadata.iter())
            .filter(|(_, summary)| summary.running_subprocess)
            .map(|((thread, terminal), summary)| (summary.seq, thread, terminal))
            .collect();
        running.sort_unstable();
        let mut by_thread: HashMap<ThreadId, Vec<String>> = HashMap::new();
        for (_, thread, terminal) in running {
            let terminals = by_thread.entry(thread.clone()).or_default();
            terminals.push(terminal.clone());
        }
        if *self.session.read(cx).running_terminals() != by_thread {
            self.session.update(cx, |session, cx| {
                session.set_running_terminals(by_thread, cx);
            });
        }
    }

    /// The right panel's tab that holds one of a thread's terminals.
    pub fn panel_of(&self, thread_id: &str, terminal: &str) -> Option<SharedString> {
        let mut surfaces = self.panels.get(thread_id).into_iter().flatten();
        let holds = |surface: &&PanelTerminals| surface.terminals.iter().any(|id| id == terminal);
        surfaces.find(holds).map(|surface| surface.id.clone())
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

    /// Where a new terminal starts: the thread's worktree, else its project.
    fn launch_location(&self, cx: &App) -> Option<Launch> {
        let session = self.session.read(cx);
        let thread_id = self.thread_id(cx)?;
        let shell = session.shell.threads.get(&thread_id);
        let (worktree, project) = match (shell, &session.selection) {
            (Some(thread), _) => (thread.worktree_path.clone(), Some(&thread.project_id)),
            (None, Selection::Draft { project, .. }) => (
                match &session.draft_workspace {
                    WorkspaceStrategy::ExistingWorktree { worktree_path, .. } => {
                        Some(worktree_path.clone())
                    }
                    _ => None,
                },
                Some(project),
            ),
            _ => (None, None),
        };
        let project_root = project.and_then(|project| session.project_root(project));
        Some(Launch {
            cwd: worktree.clone().or_else(|| project_root.clone())?,
            worktree,
            project_root,
        })
    }

    /// `allocateTerminalId`: the lowest `term-N` no drawer tab, panel tab or server terminal of
    /// the thread uses.
    fn allocate_id(&self, thread_id: &str) -> String {
        let mut used: HashSet<u32> = HashSet::new();
        let drawer = self.threads.get(thread_id);
        for id in drawer
            .into_iter()
            .flat_map(ThreadTerminals::ids)
            .chain(self.panel_ids(thread_id).iter())
            .chain(
                self.metadata
                    .keys()
                    .filter(|(thread, _)| thread == thread_id)
                    .map(|(_, terminal)| terminal),
            )
        {
            if let Some(number) = terminal_number(id) {
                used.insert(number);
            }
        }
        let next = (1..).find(|n| !used.contains(n)).unwrap_or(1);
        format!("term-{next}")
    }

    /// Sets the open thread's drawer height as a finished drag would (debug automation).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn set_height(&mut self, height: f32, cx: &mut Context<Self>) {
        if let Some((_, state)) = self.state_mut(cx) {
            state.height = height;
        }
        self.persist(cx);
        cx.notify();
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
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        let state = self.threads.entry(thread_id.clone()).or_default();
        if state.open {
            state.open = false;
            self.persist(cx);
            cx.notify();
            return;
        }
        if state.groups.is_empty() {
            // Reuse a server terminal with a running program, else any listed one, else start one.
            let panel = self.panel_ids(&thread_id);
            let suppressed = self.suppressed.get(&thread_id).cloned().unwrap_or_default();
            let mut listed: Vec<(&(String, String), &Summary)> = self
                .metadata
                .iter()
                .filter(|((thread, terminal), _)| {
                    *thread == thread_id
                        && !panel.contains(terminal)
                        && !suppressed.contains(terminal)
                })
                .collect();
            listed.sort_by_key(|(_, summary)| summary.seq);
            let reuse = listed
                .iter()
                .find(|(_, summary)| summary.running_subprocess)
                .or_else(|| listed.first())
                .map(|((_, terminal), _)| terminal.clone());
            if reuse.is_none() && self.is_read_only(cx) {
                return;
            }
            let id = reuse.unwrap_or_else(|| self.allocate_id(&thread_id));
            self.unsuppress(&thread_id, &id);
            self.threads.entry(thread_id).or_default().add_group(id);
        } else {
            state.open = true;
        }
        self.persist(cx);
        cx.notify();
        self.focus_active(window, cx);
    }

    /// Shows a terminal the server started, like a setup script's.
    pub fn reveal(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.thread_id(cx).filter(|_| self.available(cx)) else {
            return;
        };
        self.unsuppress(&thread, id);
        let state = self.threads.entry(thread).or_default();
        if state.contains(id) {
            state.active = id.to_owned();
            state.open = true;
        } else {
            state.add_group(id.to_owned());
        }
        self.persist(cx);
        cx.notify();
        self.focus_active(window, cx);
    }

    pub fn new_terminal(&mut self, owner: Owner, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        if !self.available(cx) || self.is_read_only(cx) {
            return;
        }
        let id = self.allocate_id(&thread_id);
        self.unsuppress(&thread_id, &id);
        match owner {
            Owner::Drawer => {
                self.threads.entry(thread_id).or_default().add_group(id);
                self.persist(cx);
            }
            // `addTerminalSurface`: a new tab of its own.
            Owner::Panel(_) => {
                let surface: SharedString = format!("terminal:{id}").into();
                self.panels
                    .entry(thread_id)
                    .or_default()
                    .push(PanelTerminals {
                        id: surface.clone(),
                        terminals: vec![id.clone()],
                        active: id,
                        split: Split::Horizontal,
                    });
                self.persist(cx);
                cx.emit(PanelChange::Opened(surface));
            }
        }
        cx.notify();
        self.focus_owner_active(window, cx);
    }

    /// Runs a project script in the drawer (`runProjectScript`): in an idle terminal, the active
    /// one first, or in a new one.
    pub fn run_script(&mut self, script: &Value, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(thread), Some(launch)) = (self.thread_id(cx), self.launch_location(cx)) else {
            return;
        };
        let stop_on_settle = script["stopOnSettle"] == true;
        let reused = self.idle_terminal(&thread).filter(|_| !stop_on_settle);
        let id = reused.clone().unwrap_or_else(|| self.allocate_id(&thread));
        self.unsuppress(&thread, &id);
        let state = self.threads.entry(thread.clone()).or_default();
        if state.contains(&id) {
            state.active = id.clone();
            state.open = true;
        } else {
            state.add_group(id.clone());
        }
        let mut input = json!({
            "threadId": thread,
            "terminalId": id,
            "cwd": launch.cwd,
            "env": launch.env(),
            "stopOnSettle": stop_on_settle,
        });
        if let Some(worktree) = &launch.worktree {
            input["worktreePath"] = json!(worktree);
        }
        if reused.is_none() {
            input["cols"] = json!(SCRIPT_SIZE.0);
            input["rows"] = json!(SCRIPT_SIZE.1);
        }
        // The leading space keeps the command out of the shell's history.
        let command = script["command"].as_str().unwrap_or_default();
        let write = json!({"threadId": thread, "terminalId": id, "data": format!(" {command}\r")});
        self.session.update(cx, |session, cx| {
            session.rpc("terminal.open", input, cx, move |session, result, cx| {
                if let Err(error) = result {
                    session.notice = Some(error.into());
                    return;
                }
                session.rpc("terminal.write", write, cx, |session, result, _| {
                    if let Err(error) = result {
                        session.notice = Some(error.into());
                    }
                });
            });
        });
        self.persist(cx);
        cx.notify();
        self.focus_active(window, cx);
    }

    /// `findReusableProjectScriptTerminal`: right-panel shells and the setup script's are not
    /// the drawer's to reuse.
    fn idle_terminal(&self, thread: &str) -> Option<String> {
        let panel = self.panel_ids(thread);
        let suppressed = self.suppressed.get(thread);
        let idle = |id: &str| {
            let summary = self.metadata.get(&(thread.to_owned(), id.to_owned()));
            terminal_number(id).is_some()
                && !panel.contains(id)
                && !suppressed.is_some_and(|ids| ids.contains(id))
                && !summary.is_some_and(|summary| summary.running_subprocess)
        };
        let state = self.threads.get(thread);
        if let Some(state) = state.filter(|state| state.contains(&state.active))
            && idle(&state.active)
        {
            return Some(state.active.clone());
        }
        let drawer = state.into_iter().flat_map(ThreadTerminals::ids);
        let mut listed: Vec<(&String, u64)> = self
            .metadata
            .iter()
            .filter(|((other, _), _)| other == thread)
            .map(|((_, id), summary)| (id, summary.seq))
            .collect();
        listed.sort_by_key(|(_, seq)| *seq);
        drawer
            .chain(listed.into_iter().map(|(id, _)| id))
            .find(|id| idle(id))
            .cloned()
    }

    /// Opens a right-panel Terminal tab with a new shell (the launcher's Terminal row).
    pub fn open_panel_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_terminal(Owner::Panel(SharedString::default()), window, cx);
    }

    fn panel_mut(&mut self, surface: &str, cx: &App) -> Option<&mut PanelTerminals> {
        let thread_id = self.thread_id(cx)?;
        self.panels
            .get_mut(&thread_id)?
            .iter_mut()
            .find(|panel| panel.id == surface)
    }

    /// Whether a thread still has this Terminal tab (a restored right panel keeps only those).
    pub fn has_panel(&self, thread_id: &str, surface: &str) -> bool {
        self.panels
            .get(thread_id)
            .is_some_and(|panels| panels.iter().any(|panel| panel.id == surface))
    }

    pub fn panel(&self, surface: &str, cx: &App) -> Option<&PanelTerminals> {
        let thread_id = self.thread_id(cx)?;
        self.panels
            .get(&thread_id)?
            .iter()
            .find(|panel| panel.id == surface)
    }

    /// The tab title of a panel Terminal surface: its active terminal's label.
    pub fn panel_title(&self, surface: &str, cx: &App) -> SharedString {
        let thread_id = self.thread_id(cx).unwrap_or_default();
        self.panel(surface, cx).map_or_else(
            || t("Terminal").into(),
            |panel| self.label(&thread_id, &panel.active).into(),
        )
    }

    pub fn split(
        &mut self,
        owner: Owner,
        split: Split,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        if self.is_read_only(cx) {
            return;
        }
        let id = self.allocate_id(&thread_id);
        let placed = match &owner {
            Owner::Drawer => self
                .threads
                .entry(thread_id.clone())
                .or_default()
                .split(id.clone(), split),
            Owner::Panel(surface) => match self.panel_mut(surface, cx) {
                Some(panel) if panel.terminals.len() < MAX_PER_GROUP => {
                    panel.terminals.push(id.clone());
                    panel.active = id.clone();
                    panel.split = split;
                    true
                }
                _ => false,
            },
        };
        if placed {
            self.unsuppress(&thread_id, &id);
            self.persist(cx);
            cx.notify();
            self.focus_owner_active(window, cx);
        }
    }

    pub fn cycle(
        &mut self,
        owner: Owner,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &owner {
            Owner::Drawer => {
                let Some((_, state)) = self.state_mut(cx) else {
                    return;
                };
                let Some(next) = state.cycle(forward) else {
                    return;
                };
                state.active = next;
                self.persist(cx);
            }
            Owner::Panel(surface) => {
                let Some(panel) = self.panel_mut(surface, cx) else {
                    return;
                };
                let Some(at) = panel.terminals.iter().position(|id| *id == panel.active) else {
                    return;
                };
                let count = panel.terminals.len();
                let next = if forward {
                    (at + 1) % count
                } else {
                    (at + count - 1) % count
                };
                panel.active = panel.terminals[next].clone();
                self.persist(cx);
            }
        }
        cx.notify();
        self.focus_owner_active(window, cx);
    }

    /// The close button, the tab's X and Mod+W: confirmed first (`confirmTerminalClose`).
    pub fn request_close(
        &mut self,
        owner: Owner,
        terminal_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        if self.is_read_only(cx) {
            return;
        }
        let terminal_id = match (&owner, terminal_id) {
            (_, Some(id)) => id,
            (Owner::Drawer, None) => match self.threads.get(&thread_id) {
                Some(state) => state.active.clone(),
                None => return,
            },
            (Owner::Panel(surface), None) => match self.panel(surface, cx) {
                Some(panel) => panel.active.clone(),
                None => return,
            },
        };
        let known = match &owner {
            Owner::Drawer => self
                .threads
                .get(&thread_id)
                .is_some_and(|state| state.contains(&terminal_id)),
            Owner::Panel(surface) => self
                .panel(surface, cx)
                .is_some_and(|panel| panel.terminals.contains(&terminal_id)),
        };
        if !known {
            return;
        }
        let labels = vec![self.label(&thread_id, &terminal_id)];
        cx.emit(ConfirmClose {
            labels,
            thread_id,
            target: CloseTarget::Terminal(terminal_id),
        });
    }

    /// The terminals in panel Terminal tabs. A tab closed alone names its active one first.
    pub fn panel_labels(&self, surfaces: &[SharedString], cx: &App) -> Vec<String> {
        let Some(thread_id) = self.thread_id(cx) else {
            return Vec::new();
        };
        let panels = surfaces
            .iter()
            .filter_map(|surface| self.panel(surface, cx));
        let mut ids: Vec<(bool, &String)> = panels
            .flat_map(|panel| panel.terminals.iter().map(|id| (*id == panel.active, id)))
            .collect();
        if surfaces.len() == 1 {
            ids.sort_by_key(|(active, _)| !active);
        }
        ids.into_iter()
            .map(|(_, id)| self.label(&thread_id, id))
            .collect()
    }

    pub fn request_close_surfaces(
        &mut self,
        surfaces: Vec<SharedString>,
        labels: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread_id) = self.thread_id(cx) {
            cx.emit(ConfirmClose {
                labels,
                thread_id,
                target: CloseTarget::Surfaces(surfaces),
            });
        }
    }

    /// Runs a confirmed close.
    pub fn close_target(
        &mut self,
        thread_id: &str,
        target: &CloseTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            CloseTarget::Terminal(terminal_id) => self.close(thread_id, terminal_id, window, cx),
            CloseTarget::Surfaces(surfaces) => {
                cx.emit(PanelChange::Confirmed);
                let terminals: Vec<String> = self
                    .panels
                    .get(thread_id)
                    .into_iter()
                    .flatten()
                    .filter(|panel| surfaces.contains(&panel.id))
                    .flat_map(|panel| panel.terminals.clone())
                    .collect();
                for terminal_id in terminals {
                    self.close(thread_id, &terminal_id, window, cx);
                }
            }
        }
    }

    /// Drops a terminal from the panel tab holding it; an emptied tab goes.
    fn remove_from_panel(&mut self, thread_id: &str, terminal_id: &str, cx: &mut Context<Self>) {
        let Some(panels) = self.panels.get_mut(thread_id) else {
            return;
        };
        let Some(index) = panels
            .iter()
            .position(|panel| panel.terminals.iter().any(|id| id == terminal_id))
        else {
            return;
        };
        let panel = &mut panels[index];
        let at = panel
            .terminals
            .iter()
            .position(|id| id == terminal_id)
            .unwrap_or(0);
        panel.terminals.remove(at);
        if panel.active == terminal_id {
            panel.active = panel
                .terminals
                .get(at.min(panel.terminals.len().saturating_sub(1)))
                .cloned()
                .unwrap_or_default();
        }
        if panel.terminals.is_empty() {
            let surface = panels.remove(index).id;
            cx.emit(PanelChange::Emptied(surface));
        }
    }

    /// Closes a terminal: the tab goes, the server stops the shell and deletes its history.
    pub fn close(
        &mut self,
        thread_id: &str,
        terminal_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let in_panel = self.panel_ids(thread_id).contains(terminal_id);
        if let Some(state) = self.threads.get_mut(thread_id) {
            state.remove(terminal_id);
        }
        self.remove_from_panel(thread_id, terminal_id, cx);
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
        self.persist(cx);
        cx.notify();
        if in_panel {
            self.focus_panels(window, cx);
        } else {
            self.focus_active(window, cx);
        }
    }

    fn set_active(
        &mut self,
        owner: &Owner,
        terminal_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match owner {
            Owner::Drawer => {
                if let Some((_, state)) = self.state_mut(cx)
                    && state.active != terminal_id
                {
                    state.active = terminal_id;
                    self.persist(cx);
                    cx.notify();
                }
            }
            Owner::Panel(surface) => {
                if let Some(panel) = self.panel_mut(surface, cx)
                    && panel.active != terminal_id
                {
                    panel.active = terminal_id;
                    self.persist(cx);
                    cx.notify();
                }
            }
        }
        self.focus_owner_active(window, cx);
    }

    fn focus_terminal(&mut self, terminal_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread_id) = self.thread_id(cx) else {
            return;
        };
        if let Some(pane) = self.pane(&thread_id, terminal_id, window, cx) {
            let handle = pane.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    fn focus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active) = self
            .thread_id(cx)
            .and_then(|id| self.threads.get(&id))
            .filter(|state| state.open)
            .map(|state| state.active.clone())
        else {
            return;
        };
        self.focus_terminal(&active, window, cx);
    }

    /// After a panel close, the most recent panel terminal takes focus
    /// (`focusPanelTerminalAfterClose`).
    fn focus_panels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self
            .thread_id(cx)
            .and_then(|id| self.panels.get(&id))
            .and_then(|panels| panels.last())
            .map(|panel| panel.active.clone());
        if let Some(active) = active {
            self.focus_terminal(&active, window, cx);
        }
    }

    /// Focuses the terminal a change made active: the drawer's or the newest panel tab's.
    fn focus_owner_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused_panel = self.thread_id(cx).and_then(|thread_id| {
            let panels = self.panels.get(&thread_id)?;
            panels
                .iter()
                .find(|panel| {
                    panel.terminals.iter().any(|id| {
                        self.panes.get(id).is_some_and(|(pane, _)| {
                            pane.read(cx).focus_handle(cx).contains_focused(window, cx)
                        })
                    })
                })
                .or(panels.last())
                .map(|panel| panel.active.clone())
        });
        let drawer_focused = self
            .threads
            .get(&self.thread_id(cx).unwrap_or_default())
            .is_some_and(|state| {
                state.ids().any(|id| {
                    self.panes.get(id).is_some_and(|(pane, _)| {
                        pane.read(cx).focus_handle(cx).contains_focused(window, cx)
                    })
                })
            });
        match focused_panel {
            Some(active) if !drawer_focused => self.focus_terminal(&active, window, cx),
            _ => self.focus_active(window, cx),
        }
    }

    /// Focuses a panel surface's active terminal (activating its tab).
    pub fn focus_panel(&mut self, surface: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active) = self.panel(surface, cx).map(|panel| panel.active.clone()) {
            self.focus_terminal(&active, window, cx);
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
        let read_only = self.is_read_only(cx);
        if let Some((pane, _)) = self.panes.get(terminal_id) {
            let pane = pane.clone();
            pane.update(cx, |pane, _| pane.read_only = read_only);
            return Some(pane);
        }
        let client = self.session.read(cx).client().cloned()?;
        let launch = self.launch_location(cx)?;
        let key = TerminalKey {
            thread_id: thread_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        let pane = cx.new(|cx| TerminalPane::new(client, key, launch, cx));
        let ended = cx.subscribe_in(&pane, window, |_, pane, _: &PaneEnded, window, cx| {
            // The shell exited: the tab goes on the next tick, which also tells the server.
            let key = pane.read(cx).key.clone();
            cx.defer_in(window, move |this, window, cx| {
                this.close(&key.thread_id, &key.terminal_id, window, cx);
            });
        });
        let activated = cx.subscribe(&pane, |this, pane, _: &PaneActivated, cx| {
            let id = pane.read(cx).key.terminal_id.clone();
            let Some(thread_id) = this.thread_id(cx) else {
                return;
            };
            if let Some(panel) = this
                .panels
                .get_mut(&thread_id)
                .and_then(|panels| panels.iter_mut().find(|p| p.terminals.contains(&id)))
            {
                if panel.active != id {
                    panel.active = id;
                    this.persist(cx);
                    cx.notify();
                }
            } else if let Some(state) = this.threads.get_mut(&thread_id)
                && state.active != id
            {
                state.active = id;
                this.persist(cx);
                cx.notify();
            }
        });
        let added = cx.subscribe(&pane, |this, pane, event: &AddSelection, cx| {
            let terminal_id = pane.read(cx).key.terminal_id.clone();
            let thread_id = pane.read(cx).key.thread_id.clone();
            cx.emit(AddTerminalContext {
                terminal_label: this.label(&thread_id, &terminal_id),
                terminal_id,
                line_start: event.line_start,
                line_end: event.line_end,
                text: event.text.clone(),
            });
        });
        let open = cx.subscribe(&pane, |this, _, event: &OpenPath, cx| {
            let target = event.0.clone();
            this.session
                .update(cx, |session, cx| session.open_in_editor(target, cx));
        });
        self.panes.insert(
            terminal_id.to_owned(),
            (pane.clone(), [ended, activated, added, open]),
        );
        Some(pane)
    }

    /// Types into the active terminal (debug automation).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn write_active(&mut self, data: String, cx: &mut Context<Self>) {
        if let Some(pane) = self.active_pane(cx) {
            pane.read(cx).send(data);
        }
    }

    /// The focused pane, else the drawer's active one (debug automation).
    #[cfg_attr(not(automation), allow(dead_code))]
    pub fn active_pane(&self, cx: &App) -> Option<Entity<TerminalPane>> {
        let thread_id = self.thread_id(cx)?;
        let active = self
            .threads
            .get(&thread_id)
            .map(|state| state.active.clone());
        let panel = self
            .panels
            .get(&thread_id)
            .and_then(|panels| panels.last())
            .map(|panel| panel.active.clone());
        active
            .filter(|_| self.is_open(cx))
            .or(panel)
            .and_then(|id| self.panes.get(&id).map(|(pane, _)| pane.clone()))
    }

    /// `resolveTerminalDrawerMaxHeight`: three quarters of the window, but never so tall that
    /// the chat header and the composer lose their room. May be under [`MIN_HEIGHT`].
    fn max_height(window: &Window) -> f32 {
        let viewport = f32::from(window.viewport_size().height);
        let cap = MIN_HEIGHT.max((viewport * 0.75).floor());
        let room =
            viewport - f32::from(crate::theme::TOPBAR_HEIGHT) - crate::composer::reserved_height();
        cap.min(room.max(0.))
    }

    /// `clampDrawerHeight`: at least the minimum, then at most `max` (which wins).
    fn clamp_height(height: f32, max: f32) -> f32 {
        height.round().max(MIN_HEIGHT).min(max)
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

    /// Shows an action button's popover after the hover delay; hides it when the pointer leaves.
    fn hover_tip(&mut self, id: SharedString, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            self.tip = Some((id.clone(), false));
            self._tip_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TIP_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    if let Some((current, shown)) = this.tip.as_mut()
                        && *current == id
                    {
                        *shown = true;
                        cx.notify();
                    }
                });
            }));
        } else if self.tip.as_ref().is_some_and(|(current, _)| *current == id) {
            let shown = self.tip.take().is_some_and(|(_, shown)| shown);
            self._tip_task = None;
            if shown {
                cx.notify();
            }
        }
    }

    /// `TerminalActionButton`: the popover sits 6px below the button, centred on it.
    #[allow(clippy::too_many_arguments)]
    fn action_button(
        &self,
        id: SharedString,
        icon_name: &'static str,
        label: String,
        disabled: bool,
        sidebar: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui_kit::Div {
        let theme = theme(cx).clone();
        let hover = if sidebar {
            theme.accent.opacity(0.7)
        } else {
            theme.accent
        };
        let shown = self
            .tip
            .as_ref()
            .is_some_and(|(current, shown)| *current == id && *shown);
        let hover_id = id.clone();
        div()
            .relative()
            .flex()
            .when(sidebar, Styled::h_full)
            .child(
                div()
                    .id(id)
                    .flex()
                    .items_center()
                    .when(sidebar, |button| button.h_full().px_1())
                    .when(!sidebar, Styled::p_1)
                    .text_color(theme.foreground.opacity(0.9))
                    .child(icon(icon_name, dp(13.), theme.foreground.opacity(0.9)))
                    .when(disabled, |button| button.opacity(0.64))
                    .when(!disabled, |button| {
                        button
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(
                                cx.listener(move |this, _, window, cx| on_click(this, window, cx)),
                            )
                    })
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.hover_tip(hover_id.clone(), *hovered, cx);
                    })),
            )
            .when(shown, |slot| {
                slot.child(
                    // Base UI's collision shift: centred, but kept 5px inside the window.
                    div()
                        .absolute()
                        .top(relative(1.))
                        .mt(dp(6.))
                        .left(relative(0.5))
                        .size_0()
                        .child(
                            deferred(
                                gpui_kit::anchored()
                                    .anchor(gpui_kit::Anchor::TopCenter)
                                    .snap_to_window_with_margin(dp(5.))
                                    .child(tip_box(label, &theme).whitespace_nowrap()),
                            )
                            .with_priority(3),
                        ),
                )
            })
    }

    fn actions(
        &self,
        owner: &Owner,
        sidebar: bool,
        at_limit: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = theme(cx).clone();
        let suffix = |base: &str, keys: &str| format!("{base} ({})", shortcut_label(keys));
        let split_label = |base: &str, full: String, keys: &str| {
            if at_limit { full } else { suffix(base, keys) }
        };
        let scope = match owner {
            Owner::Drawer => "drawer".to_owned(),
            Owner::Panel(surface) => surface.to_string(),
        };
        let id = |name: &str| SharedString::from(format!("{scope}-{name}"));
        let (o1, o2, o3, o4) = (owner.clone(), owner.clone(), owner.clone(), owner.clone());
        let read_only = self.is_read_only(cx);
        let buttons = [
            self.action_button(
                id("terminal-split"),
                "square-split-horizontal",
                split_label(
                    t("Split Terminal Horizontally"),
                    tr!(
                        "Split Terminal Horizontally (max {max} per group)",
                        max = MAX_PER_GROUP
                    ),
                    "Mod+D",
                ),
                at_limit || read_only,
                sidebar,
                cx,
                move |this, window, cx| this.split(o1.clone(), Split::Horizontal, window, cx),
            ),
            self.action_button(
                id("terminal-split-vertical"),
                "square-split-vertical",
                split_label(
                    t("Split Terminal Vertically"),
                    tr!(
                        "Split Terminal Vertically (max {max} per group)",
                        max = MAX_PER_GROUP
                    ),
                    "Mod+Shift+D",
                ),
                at_limit || read_only,
                sidebar,
                cx,
                move |this, window, cx| this.split(o2.clone(), Split::Vertical, window, cx),
            ),
            self.action_button(
                id("terminal-new"),
                "plus",
                suffix(t("New Terminal"), "Mod+N"),
                read_only,
                sidebar,
                cx,
                move |this, window, cx| this.new_terminal(o3.clone(), window, cx),
            ),
            self.action_button(
                id("terminal-close"),
                "trash-2",
                suffix(t("Close Terminal"), "Mod+W"),
                read_only,
                sidebar,
                cx,
                move |this, _, cx| this.request_close(o4.clone(), None, cx),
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
                            .h(dp(16.))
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

    #[allow(clippy::too_many_arguments)]
    fn sidebar(
        &self,
        owner: &Owner,
        thread_id: &str,
        groups: &[Group],
        active: &str,
        at_limit: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx).clone();
        let show_headers = groups.len() > 1 || groups.iter().any(|g| g.terminals.len() > 1);
        let mut list = div()
            .id("terminal-tabs")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_1()
            .py_1();
        for group in groups {
            let is_active_group = group.terminals.iter().any(|id| id == active);
            let count = group.terminals.len();
            let (group_icon, group_label) = match (count > 1, group.split) {
                (false, _) => ("square", t("Single")),
                (true, Split::Vertical) => (
                    "square-split-vertical",
                    crate::i18n::meaning(0x8439_849a_7c71_3585, "Stacked"),
                ),
                (true, Split::Horizontal) => ("square-split-horizontal", t("Side by side")),
            };
            let target = if is_active_group {
                active.to_owned()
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
                let owner = owner.clone();
                column = column.child(
                    div()
                        .id(SharedString::from(format!("group-{}", group.id)))
                        .flex()
                        .h(px(22.))
                        .w_full()
                        .cursor_pointer()
                        .items_center()
                        .gap_1()
                        .rounded(dp(4.))
                        .px_1p5()
                        .text_size(dp(11.))
                        .text_color(fg)
                        .when(is_active_group, |row| row.bg(theme.accent.opacity(0.5)))
                        .when(!is_active_group, |row| {
                            row.hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                        })
                        .child(icon(group_icon, dp(12.), fg))
                        .child(div().min_w_0().flex_1().truncate().child(group_label))
                        .child(
                            div()
                                .text_size(dp(10.))
                                .text_color(theme.muted_foreground.opacity(0.7))
                                .child(count.to_string()),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.set_active(&owner, target.clone(), window, cx);
                        })),
                );
            }
            let mut tabs = div().flex().flex_col().gap_0p5();
            for terminal_id in &group.terminals {
                let is_active = terminal_id == active;
                let label = self.label(thread_id, terminal_id);
                let close_label = if is_active {
                    tr!(
                        "Close {terminal} ({shortcut})",
                        terminal = label,
                        shortcut = shortcut_label("Mod+W")
                    )
                } else {
                    tr!("Close {title}", title = label)
                };
                let fg = if is_active {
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
                let read_only = self.is_read_only(cx);
                let (activate_owner, close_owner) = (owner.clone(), owner.clone());
                tabs = tabs.child(
                    div()
                        .id(row_id)
                        .group(group_name.clone())
                        .flex()
                        .h(dp(24.))
                        .w_full()
                        .cursor_pointer()
                        .items_center()
                        .gap_0p5()
                        .rounded(dp(6.))
                        .pl_1p5()
                        .text_xs()
                        .text_color(fg)
                        .when(is_active, |row| row.bg(theme.accent))
                        .when(!is_active, |row| {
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
                                .size(dp(16.))
                                .rounded(dp(4.))
                                .hover(|style| style.bg(theme.muted))
                                .child(
                                    div()
                                        .group_hover(group_name.clone(), Styled::invisible)
                                        .child(icon("square-terminal", dp(12.), fg)),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .invisible()
                                        .group_hover(group_name, Styled::visible)
                                        .child(icon("x", dp(12.), fg)),
                                )
                                .when(read_only, |button| button.opacity(0.64))
                                .when(!read_only, |button| {
                                    button.tip(close_label).on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.request_close(
                                                close_owner.clone(),
                                                Some(close.clone()),
                                                cx,
                                            );
                                        },
                                    ))
                                }),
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
                            this.set_active(&activate_owner, activate.clone(), window, cx);
                        })),
                );
            }
            column = column.child(tabs);
            list = list.child(column);
        }
        div()
            .flex()
            .flex_col()
            .w(dp(144.))
            .min_w(dp(144.))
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
                            .children(self.actions(owner, true, at_limit, cx)),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    /// The terminals of one owner: the active group's panes (split as the group says), the
    /// tab sidebar when there is more than one terminal, else the floating action group.
    fn body(
        &mut self,
        owner: Owner,
        thread_id: &str,
        groups: &[Group],
        active: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (gpui_kit::Div, Option<AnyElement>) {
        let theme = theme(cx).clone();
        let count: usize = groups.iter().map(|group| group.terminals.len()).sum();
        let group = groups
            .iter()
            .find(|group| group.terminals.iter().any(|id| id == active))
            .or(groups.first())
            .cloned();
        let at_limit = group
            .as_ref()
            .is_some_and(|group| group.terminals.len() >= MAX_PER_GROUP);
        let has_sidebar = count > 1;
        let mut panes = div().flex().size_full().min_w_0().overflow_hidden();
        if let Some(group) = &group {
            let vertical = group.split == Split::Vertical;
            if vertical {
                panes = panes.flex_col();
            }
            for (index, terminal_id) in group.terminals.iter().enumerate() {
                let Some(pane) = self.pane(thread_id, terminal_id, window, cx) else {
                    continue;
                };
                let border = if terminal_id == active {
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
                        .when(index > 0 && vertical, Styled::border_t_1)
                        .when(index > 0 && !vertical, Styled::border_l_1)
                        .child(pane),
                );
            }
        }
        let content = div().min_h_0().w_full().flex_1().child(
            div()
                .flex()
                .h_full()
                .min_h_0()
                .bg(theme.background)
                .when(has_sidebar, Styled::gap_1p5)
                .child(div().min_w_0().flex_1().h_full().child(panes))
                .when(has_sidebar, |row| {
                    row.child(self.sidebar(&owner, thread_id, groups, active, at_limit, cx))
                }),
        );
        // Painted last so it floats over the terminal (`z-20`).
        let floating = (!has_sidebar).then(|| {
            div()
                .absolute()
                .top(dp(8.))
                .right(dp(8.))
                .child(
                    div()
                        .id("terminal-floating-actions")
                        // Clicks on the group must not reach the terminal under it.
                        .occlude()
                        .flex()
                        .items_center()
                        .rounded(dp(6.))
                        .border_1()
                        .border_color(theme.border.opacity(0.8))
                        .bg(theme.background)
                        .shadow_xs()
                        .map(crate::ui::css_blur)
                        .children(self.actions(&owner, false, at_limit, cx)),
                )
                .into_any_element()
        });
        (content, floating)
    }

    fn with_terminal_actions(
        element: gpui_kit::Stateful<gpui_kit::Div>,
        owner: Owner,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let (o1, o2, o3, o4, o5, o6) = (
            owner.clone(),
            owner.clone(),
            owner.clone(),
            owner.clone(),
            owner.clone(),
            owner,
        );
        element
            .on_action(cx.listener(move |this, _: &SplitTerminal, window, cx| {
                this.split(o1.clone(), Split::Horizontal, window, cx);
            }))
            .on_action(
                cx.listener(move |this, _: &SplitTerminalVertical, window, cx| {
                    this.split(o2.clone(), Split::Vertical, window, cx);
                }),
            )
            .on_action(cx.listener(move |this, _: &NewTerminal, window, cx| {
                this.new_terminal(o3.clone(), window, cx);
            }))
            .on_action(cx.listener(move |this, _: &CloseTerminal, _, cx| {
                this.request_close(o4.clone(), None, cx);
            }))
            .on_action(cx.listener(move |this, _: &PreviousTerminal, window, cx| {
                this.cycle(o5.clone(), false, window, cx);
            }))
            .on_action(cx.listener(move |this, _: &NextTerminal, window, cx| {
                this.cycle(o6.clone(), true, window, cx);
            }))
    }

    /// A right-panel Terminal surface (`mode="panel"`): no resize handle or top border.
    pub fn render_panel(
        &mut self,
        surface: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(thread_id) = self.thread_id(cx) else {
            return div().into_any_element();
        };
        let Some(panel) = self.panel(surface, cx).cloned() else {
            return div().into_any_element();
        };
        let owner = Owner::Panel(panel.id.clone());
        let groups = vec![Group {
            id: panel.id.to_string(),
            terminals: panel.terminals.clone(),
            split: panel.split,
        }];
        let theme = theme(cx).clone();
        let (content, floating) = self.body(
            owner.clone(),
            &thread_id,
            &groups,
            &panel.active,
            window,
            cx,
        );
        let root = div()
            .id(SharedString::from(format!("panel-{}", panel.id)))
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .h_full()
            .min_w_0()
            .overflow_hidden()
            .bg(theme.background);
        Self::with_terminal_actions(root, owner, cx)
            .child(content)
            .children(floating)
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
        let open = state.open && !state.groups.is_empty();
        let share = self.slide.at(open, thread_id.clone(), window, cx);
        if share <= 0. || state.groups.is_empty() {
            return div().into_any_element();
        }
        let theme = theme(cx).clone();
        let max = Self::max_height(window);
        let height = self.drag_height.unwrap_or(state.height);
        let height = Self::clamp_height(height, max);

        if self.drag.is_some() {
            let entity = cx.entity();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                entity.update(cx, |this, cx| {
                    if let Some((start_y, start_height)) = this.drag {
                        let next = Self::clamp_height(
                            start_height + (start_y - f32::from(event.position.y)),
                            Self::max_height(window),
                        );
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
                        this.persist(cx);
                    }
                    cx.notify();
                });
            });
        }

        let (content, floating) = self.body(
            Owner::Drawer,
            &thread_id,
            &state.groups,
            &state.active,
            window,
            cx,
        );
        let root = div()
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
            .border_color(theme.border.opacity(0.8));
        let drawer = Self::with_terminal_actions(root, Owner::Drawer, cx)
            // The invisible 6px resize strip over the top border.
            .child(
                div()
                    .id("terminal-resize")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(dp(6.))
                    .cursor_row_resize()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_handle_down)),
            )
            .child(content)
            .children(floating);
        if share >= 1. {
            return drawer.into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .flex_none()
            .h(px(height * share))
            .overflow_hidden()
            .child(drawer)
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
        assert_eq!(terminal_number("term-12-x"), Some(12));
        assert_eq!(terminal_number("build"), None);
    }

    #[test]
    fn tabs_split_and_close_like_the_store() {
        let mut state = ThreadTerminals::default();
        state.add_group("term-1".into());
        assert_eq!(state.active, "term-1");
        assert!(state.split("term-2".into(), Split::Vertical));
        assert_eq!(state.active, "term-2");
        assert_eq!(state.groups[0].terminals, ["term-1", "term-2"]);
        assert!(state.split("term-3".into(), Split::Vertical));
        assert!(state.split("term-4".into(), Split::Vertical));
        assert!(
            !state.split("term-9".into(), Split::Vertical),
            "max 4 per group"
        );
        state.add_group("term-5".into());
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

    #[test]
    fn state_round_trips_through_the_web_shape() {
        let mut state = ThreadTerminals::default();
        state.add_group("term-1".into());
        state.split("term-2".into(), Split::Vertical);
        state.add_group("term-3".into());
        state.height = 312.;
        let value = state.to_json();
        assert_eq!(value["terminalIds"], json!(["term-1", "term-2", "term-3"]));
        assert_eq!(value["terminalGroups"][0]["splitDirection"], "vertical");
        assert_eq!(value["activeTerminalGroupId"], "group-term-3");
        assert_eq!(ThreadTerminals::from_json(&value), Some(state));

        let panel = PanelTerminals {
            id: "terminal:term-4".into(),
            terminals: vec!["term-4".into(), "term-5".into()],
            active: "term-5".into(),
            split: Split::Vertical,
        };
        let restored = PanelTerminals::from_json(&panel.to_json()).expect("panel");
        assert_eq!(
            (
                restored.id,
                restored.terminals,
                restored.active,
                restored.split
            ),
            (panel.id, panel.terminals, panel.active, panel.split)
        );
    }

    #[test]
    fn reconcile_adds_new_and_drops_vanished_terminals() {
        let mut state = ThreadTerminals::default();
        state.add_group("term-1".into());
        state.add_group("term-2".into());
        state.active = "term-1".into();
        // term-2 was listed before and is gone; term-3 is new.
        state.reconcile(
            &["term-1".into(), "term-3".into()],
            &["term-1".into(), "term-2".into()],
        );
        let ids: Vec<&String> = state.ids().collect();
        assert_eq!(ids, ["term-1", "term-3"]);
        // A fresh manager (no previous ids) drops nothing.
        state.reconcile(&[], &[]);
        assert_eq!(state.ids().count(), 2);
    }
}
