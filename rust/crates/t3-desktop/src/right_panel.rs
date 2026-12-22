//! The right panel (`RightPanelTabs.tsx`, `rightPanelStore.ts`): each thread's own tabs of
//! surfaces (Diff, Device, Terminal), the "Open a surface" launcher, the add-surface menu, the window's
//! top-right layout controls while it is open, and its resizable width.

use std::collections::HashMap;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, DispatchPhase, Entity, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::{Map, Value};
use t3_client::store::ThreadIndicator;
use t3_client::t3_protocol::common::ThreadId;

use crate::attachment_view::{FilePreview, Item, Origin};
use crate::device_panel::{Device, DevicePanel, DevicePanelEvent};
use crate::diff::DiffPanel;
use crate::files::{FilesEvent, FilesPanel, Target};
use crate::issues::IssuesView;
use crate::linked_items::{LinkedItems, LinkedItemsEvent};
use crate::pr_detail::{PrDetail, PrRef};
use crate::session::side_chat::{OpenSideChat, SideChatDeleted};
use crate::session::{Selection, Session};
use crate::settings::widgets::kbd;
use crate::side_chat::{SideChatEvent, SideChatPane};
use crate::terminal::drawer::{PanelChange, TerminalDrawer};
use crate::subagents::{Intent, OpenSubagent, Subagents, opens_in_panel};
use crate::theme::{INFO, RADIUS, TOPBAR_HEIGHT, Theme};
use crate::ui::{icon, popup, theme, tip};

/// `PREVIEW_PANEL_DEFAULT_WIDTH` / `_MIN_WIDTH` / `_MAX_WIDTH_FRACTION` / `SIBLING_COLUMN_MIN_WIDTH`.
pub const DEFAULT_WIDTH: f32 = 540.;
const MIN_WIDTH: f32 = 360.;
const MAX_FRACTION: f32 = 0.7;
const SIBLING_MIN_WIDTH: f32 = 360.;
/// Per-thread widths (`t3code:preview-panel-width:<thread>`).
const WIDTHS_KEY: &str = "previewPanelWidths";
/// Per-thread tabs (`t3code:right-panel-state:v2`'s `byThreadKey`).
const STATE_KEY: &str = "rightPanelState";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Surface {
    Diff,
    Device,
    /// A Terminal tab (`terminal:<first id>`); its terminals live in the drawer.
    Terminal(SharedString),
    /// The workspace tree (`files`).
    Files,
    /// A workspace file or folder (`file:<path>`).
    File(SharedString),
    /// A pull request (`pull-request:<project>:[<host>:]<repository>:<number>`).
    PullRequest(SharedString),
    /// An issue (`issue:<project>:<tracker>:[<host>:]<scope>:<key>`).
    Issue(SharedString),
    /// A sent file (`attachment:<id>`).
    Attachment(SharedString),
    /// A side chat or a subagent (`thread:<id>`).
    Thread(SharedString),
    /// The thread's linked issues and pull requests (`pull-requests`).
    LinkedItems,
    Subagents,
}

impl Surface {
    /// The surface's id in saved state (`RightPanelSurface.id`).
    fn id(&self) -> &str {
        match self {
            Surface::Diff => "diff",
            Surface::Device => "device",
            Surface::Terminal(id) => id,
            Surface::Files => "files",
            Surface::LinkedItems => "pull-requests",
            Surface::Subagents => "subagents",
            Surface::File(id)
            | Surface::PullRequest(id)
            | Surface::Issue(id)
            | Surface::Attachment(id)
            | Surface::Thread(id) => id,
        }
    }

    /// `pullRequestSurfaceId`; a thread's own panel leaves the environment out.
    pub fn pull_request(reference: &PrRef) -> Self {
        let host = reference
            .host
            .as_deref()
            .map(|host| format!("{}:", encode_component(&host.to_lowercase())))
            .unwrap_or_default();
        Surface::PullRequest(
            format!(
                "pull-request:{}:{host}{}:{}",
                encode_component(&reference.project_id),
                encode_component(&reference.repository),
                reference.number
            )
            .into(),
        )
    }

    /// `issueSurfaceId`, from an issue or a thread's link to one.
    pub fn issue(issue: &Value) -> Option<Self> {
        let field = |key: &str| issue[key].as_str().filter(|text| !text.is_empty());
        let host = field("host")
            .map(|host| format!("{}:", encode_component(&host.to_lowercase())))
            .unwrap_or_default();
        Some(Surface::Issue(
            format!(
                "issue:{}:{}:{host}{}:{}",
                encode_component(field("projectId")?),
                field("tracker")?,
                encode_component(&field("scope")?.to_lowercase()),
                encode_component(field("key")?)
            )
            .into(),
        ))
    }

    /// The issue an `issue:` id names, as a list row holds it.
    fn issue_ref(&self) -> Option<Value> {
        let Surface::Issue(id) = self else {
            return None;
        };
        let parts: Vec<String> = id
            .strip_prefix("issue:")?
            .split(':')
            .map(crate::chips::percent_decode)
            .collect();
        let (project, tracker, host, scope, key) = match parts.as_slice() {
            [project, tracker, scope, key] => (project, tracker, "", scope, key),
            [project, tracker, host, scope, key] => (project, tracker, host.as_str(), scope, key),
            _ => return None,
        };
        Some(serde_json::json!({
            "projectId": project,
            "tracker": tracker,
            "host": host,
            "scope": scope,
            "key": key,
        }))
    }

    /// The pull request a `pull-request:` id names.
    fn pull_request_ref(&self) -> Option<PrRef> {
        let Surface::PullRequest(id) = self else {
            return None;
        };
        let parts: Vec<String> = id
            .strip_prefix("pull-request:")?
            .split(':')
            .map(crate::chips::percent_decode)
            .collect();
        let (project_id, host, repository, number) = match parts.as_slice() {
            [project, repository, number] => (project, None, repository, number),
            [project, host, repository, number] => {
                (project, Some(host.clone()), repository, number)
            }
            _ => return None,
        };
        Some(PrRef {
            project_id: project_id.clone(),
            host,
            repository: repository.clone(),
            number: number.parse().ok()?,
        })
    }

    /// A file tab's workspace path.
    pub fn file_path(&self) -> Option<&str> {
        match self {
            Surface::File(id) => id.strip_prefix("file:"),
            _ => None,
        }
    }

    fn thread(id: &ThreadId) -> Self {
        Surface::Thread(format!("thread:{id}").into())
    }

    /// The thread a side chat's tab shows.
    fn thread_id(&self) -> Option<ThreadId> {
        match self {
            Surface::Thread(id) => id.strip_prefix("thread:").map(ThreadId::from),
            _ => None,
        }
    }

    fn file(path: &str) -> Self {
        Surface::File(format!("file:{path}").into())
    }

    fn from_id(id: &str) -> Option<Self> {
        match id {
            "diff" => Some(Surface::Diff),
            "device" => Some(Surface::Device),
            "files" => Some(Surface::Files),
            "pull-requests" => Some(Surface::LinkedItems),
            "subagents" => Some(Surface::Subagents),
            _ if id.starts_with("file:") => Some(Surface::File(id.to_owned().into())),
            _ if id.starts_with("thread:") => Some(Surface::Thread(id.to_owned().into())),
            _ if id.starts_with("terminal:") => Some(Surface::Terminal(id.to_owned().into())),
            _ if id.starts_with("pull-request:") => {
                let surface = Surface::PullRequest(id.to_owned().into());
                surface.pull_request_ref().map(|_| surface)
            }
            _ if id.starts_with("issue:") => {
                let surface = Surface::Issue(id.to_owned().into());
                surface.issue_ref().map(|_| surface)
            }
            _ => None,
        }
    }
}

/// What a launcher row opens: a surface as is, or a new Terminal tab.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Launch {
    Files,
    Diff,
    Device,
    Terminal,
    PullRequest,
    LinkedItems,
    Subagents,
    SideChat,
}

/// One thread's panel (`ThreadRightPanelState`).
#[derive(Clone, Debug, Default)]
struct PanelState {
    open: bool,
    maximized: bool,
    surfaces: Vec<Surface>,
    active: Option<Surface>,
    /// The file tab that the next single-click file replaces (`tabMode: "preview"`).
    preview: Option<Surface>,
    /// Per tab, the breadcrumb trail kept after moving up (`folderTrail`).
    trails: HashMap<String, String>,
}

/// A launcher or add-menu row (`SurfaceAction`).
struct Action {
    label: &'static str,
    icon: &'static str,
    shortcut: &'static str,
    surface: Option<Launch>,
    reason: &'static str,
}

const ACTIONS: [Action; 9] = [
    Action {
        label: "Browser",
        icon: "globe",
        shortcut: "B",
        surface: None,
        reason: "Only available in the desktop app.",
    },
    Action {
        label: "Terminal",
        icon: "square-terminal",
        shortcut: "T",
        surface: Some(Launch::Terminal),
        reason: "Not available in this environment.",
    },
    Action {
        label: "Files",
        icon: "files",
        shortcut: "F",
        surface: Some(Launch::Files),
        reason: "Available when a project is open.",
    },
    Action {
        label: "Diff",
        icon: "file-diff",
        shortcut: "D",
        surface: Some(Launch::Diff),
        reason: "Available for Git repositories.",
    },
    Action {
        label: "Pull request",
        icon: "git-pull-request",
        shortcut: "P",
        surface: Some(Launch::PullRequest),
        reason: "No pull request on this branch yet.",
    },
    Action {
        label: "Linked items",
        icon: "link",
        shortcut: "L",
        surface: Some(Launch::LinkedItems),
        reason: "No linked items available.",
    },
    Action {
        label: "Device",
        icon: "smartphone",
        shortcut: "M",
        surface: Some(Launch::Device),
        reason: "Available from a thread.",
    },
    Action {
        label: "Subagents",
        icon: "bot",
        shortcut: "A",
        surface: Some(Launch::Subagents),
        reason: "No subagents in this thread yet.",
    },
    Action {
        label: "Side chat",
        icon: "messages-square",
        shortcut: "S",
        surface: Some(Launch::SideChat),
        reason: "Side chats start after the first message.",
    },
];

pub struct RightPanel {
    session: Entity<Session>,
    pub device: Entity<DevicePanel>,
    pub diff: Entity<DiffPanel>,
    pub files: Entity<FilesPanel>,
    terminal: Entity<TerminalDrawer>,
    threads: HashMap<String, PanelState>,
    pub add_menu_open: bool,
    over_add_trigger: bool,
    /// The launcher's keyboard highlight (`highlightIndex`).
    highlight: Option<usize>,
    focus: FocusHandle,
    /// A drag of the left edge: the pointer's start x and the start width.
    drag: Option<(f32, f32)>,
    drag_width: Option<f32>,
    /// The terminal drawer's state, for its toggle (set by the workspace).
    pub terminal_open: bool,
    pub terminal_available: bool,
    /// A confirm dialog is up (set by the workspace).
    pub modal_open: bool,
    /// Pull request tabs' panels, by thread and surface id, made when first shown.
    pull_requests: HashMap<(String, SharedString), Entity<PrDetail>>,
    /// Issue tabs' panels, likewise.
    issues: HashMap<(String, SharedString), Entity<IssuesView>>,
    /// Sent files' previews, by thread and surface id.
    attachments: HashMap<(String, SharedString), Entity<FilePreview>>,
    /// The Linked items and Subagents tabs' panels for the open thread, made when first shown.
    linked_items: Option<Entity<LinkedItems>>,
    subagents: Option<Entity<Subagents>>,
    /// The open tab menu and its tab.
    menu: Option<(MenuState, Surface)>,
    /// Shift-clicked tabs: from the active one to this one.
    selected_to: Option<Surface>,
    menu_focus: FocusHandle,
    /// The side chat on screen; a hidden one holds no subscription.
    side_chat: Option<(ThreadId, Entity<SideChatPane>)>,
    /// The side chat's composer takes the focus once it is drawn.
    focus_side_chat: bool,
}

/// `encodeURIComponent`.
fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub fn toggle_label(cx: &App) -> String {
    match crate::keybindings::shortcut("rightPanel.toggle", "mod+alt+b", cx) {
        Some(spec) => format!("Toggle right panel ({})", crate::keybindings::label(&spec)),
        None => "Toggle right panel".to_owned(),
    }
}

impl Focusable for RightPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// What the panel asks of the chat beside it.
pub enum RightPanelEvent {
    /// Float a device over a thread's chat.
    FloatDevice { thread: String, device: Device },
    /// Open "Set up devices".
    SetupDevices,
    /// A reference for the end of the thread's draft.
    AddToChat(String),
    /// Open the "Link pull request" dialog.
    LinkPullRequest(ThreadId),
}

impl gpui_kit::EventEmitter<RightPanelEvent> for RightPanel {}

impl PanelState {
    /// Brings `surface` forward, adding its tab first, and opens the panel.
    fn show(&mut self, surface: Surface) {
        if !self.surfaces.contains(&surface) {
            self.surfaces.push(surface.clone());
        }
        self.active = Some(surface);
        self.open = true;
    }

    /// Drops a tab; its neighbour becomes active, and the last one closes the panel
    /// (`isOpen: surfaces.length > 0 && isOpen`).
    fn remove(&mut self, surface: &Surface) {
        let index = self.surfaces.iter().position(|s| s == surface);
        self.surfaces.retain(|s| s != surface);
        if self.active.as_ref() == Some(surface) {
            self.active = index
                .and_then(|index| {
                    self.surfaces
                        .get(index)
                        .or_else(|| self.surfaces.get(index.saturating_sub(1)))
                })
                .cloned();
        }
        self.open = self.open && !self.surfaces.is_empty();
    }
}

impl RightPanel {
    pub fn new(
        session: Entity<Session>,
        terminal: Entity<TerminalDrawer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let device = cx.new(|cx| DevicePanel::new(session.clone(), cx));
        let diff = cx.new(|cx| DiffPanel::new(session.clone(), window, cx));
        let files = cx.new(|cx| FilesPanel::new(session.clone(), window, cx));
        cx.subscribe(&files, |this, _, event: &FilesEvent, cx| match event {
            FilesEvent::Open { path, kept } => this.open_file(path, *kept, cx),
            FilesEvent::Navigate {
                path,
                trail,
                keep_source,
            } => this.navigate_folder(path, trail, *keep_source, cx),
            FilesEvent::AddToChat(_) => {}
        })
        .detach();
        cx.subscribe(&device, |this, _, event: &DevicePanelEvent, cx| {
            match event {
                DevicePanelEvent::Float {
                    thread,
                    device,
                    closes,
                } => {
                    cx.emit(RightPanelEvent::FloatDevice {
                        thread: thread.clone(),
                        device: device.clone(),
                    });
                    if !closes {
                        return;
                    }
                    this.threads.entry(thread.clone()).or_default().open = false;
                }
                DevicePanelEvent::Reveal(thread) => {
                    let state = this.threads.entry(thread.clone()).or_default();
                    state.show(Surface::Device);
                }
                DevicePanelEvent::NeedsSetup => {
                    cx.emit(RightPanelEvent::SetupDevices);
                    return;
                }
                DevicePanelEvent::Closed(thread) => {
                    this.threads
                        .entry(thread.clone())
                        .or_default()
                        .remove(&Surface::Device);
                }
            }
            this.persist(cx);
            this.sync(cx);
        })
        .detach();
        cx.observe(&session, |this, _, cx| this.sync(cx)).detach();
        cx.subscribe(&session, |this, _, event: &OpenSideChat, cx| {
            let state = this.threads.entry(event.parent.clone()).or_default();
            state.show(Surface::thread(&event.chat));
            this.focus_side_chat = true;
            this.add_menu_open = false;
            this.persist(cx);
            this.sync(cx);
        })
        .detach();
        cx.subscribe(&session, |this, _, event: &SideChatDeleted, cx| {
            let surface = Surface::thread(&event.0);
            for state in this.threads.values_mut() {
                if state.surfaces.contains(&surface) {
                    state.remove(&surface);
                }
            }
            this.persist(cx);
            this.sync(cx);
        })
        .detach();
        // Terminal tab titles follow the running program.
        cx.observe(&terminal, |_, _, cx| cx.notify()).detach();
        cx.subscribe(&terminal, |this, _, event: &PanelChange, cx| match event {
            PanelChange::Opened(id) => this.open(Surface::Terminal(id.clone()), cx),
            PanelChange::Emptied(id) => this.remove_surface(&Surface::Terminal(id.clone()), cx),
        })
        .detach();
        let threads = Self::load(&terminal, cx);
        Self {
            session,
            device,
            diff,
            files,
            terminal,
            threads,
            add_menu_open: false,
            over_add_trigger: false,
            highlight: None,
            focus: cx.focus_handle(),
            drag: None,
            drag_width: None,
            terminal_open: false,
            terminal_available: false,
            modal_open: false,
            pull_requests: HashMap::new(),
            issues: HashMap::new(),
            attachments: HashMap::new(),
            linked_items: None,
            subagents: None,
            menu: None,
            selected_to: None,
            menu_focus: cx.focus_handle(),
            side_chat: None,
            focus_side_chat: false,
        }
    }

    /// The side chat tab's pane, made when it comes on screen.
    fn side_chat_pane(
        &mut self,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SideChatPane> {
        let shown = self.side_chat.as_ref().filter(|(id, _)| *id == thread);
        let pane = if let Some((_, pane)) = shown {
            pane.clone()
        } else {
            let session = self.session.clone();
            let id = thread.clone();
            let pane = cx.new(|cx| SideChatPane::new(session, id, window, cx));
            let surface = Surface::thread(&thread);
            cx.subscribe(
                &pane,
                move |this, _, event: &SideChatEvent, cx| match event {
                    SideChatEvent::AddToChat(reference) => {
                        cx.emit(RightPanelEvent::AddToChat(reference.clone()));
                    }
                    SideChatEvent::Close => this.close_surface(surface.clone(), cx),
                },
            )
            .detach();
            self.side_chat = Some((thread, pane.clone()));
            pane
        };
        if std::mem::take(&mut self.focus_side_chat) {
            let pane = pane.clone();
            window.defer(cx, move |window, cx| {
                pane.update(cx, |pane, cx| pane.focus(window, cx));
            });
        }
        pane
    }

    /// `openPullRequest`: the pull request's tab, added or brought forward, and the panel open.
    pub fn open_pull_request(&mut self, reference: &PrRef, cx: &mut Context<Self>) {
        self.open(Surface::pull_request(reference), cx);
    }

    /// `openIssue`: the issue's tab, likewise.
    pub fn open_issue(&mut self, issue: &Value, cx: &mut Context<Self>) {
        if let Some(surface) = Surface::issue(issue) {
            self.open(surface, cx);
        }
    }

    /// The issue tab's panel for this thread, made on first show.
    fn issue_panel(
        &mut self,
        surface: &Surface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<IssuesView>> {
        let Surface::Issue(id) = surface else {
            return None;
        };
        let key = (self.thread_key(cx)?, id.clone());
        if let Some(panel) = self.issues.get(&key) {
            return Some(panel.clone());
        }
        let entry = surface.issue_ref()?;
        let session = self.session.clone();
        let panel = cx.new(|cx| IssuesView::single(session, entry, window, cx));
        self.issues.insert(key, panel.clone());
        Some(panel)
    }

    /// `openAttachment`: a sent file's tab.
    pub fn open_attachment(&mut self, item: Item, cx: &mut Context<Self>) {
        let (Some(thread), Origin::Sent(sent)) = (self.thread_key(cx), &item.origin) else {
            return;
        };
        let id: SharedString = format!("attachment:{}", sent.id).into();
        self.attachments
            .entry((thread, id.clone()))
            .or_insert_with(|| cx.new(|cx| FilePreview::new(item, cx)));
        self.open(Surface::Attachment(id), cx);
    }

    fn attachment(&self, id: &SharedString, cx: &App) -> Option<&Entity<FilePreview>> {
        self.attachments.get(&(self.thread_key(cx)?, id.clone()))
    }

    /// The pull request tab's panel for this thread, made on first show.
    fn pull_request_panel(
        &mut self,
        surface: &Surface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PrDetail>> {
        let Surface::PullRequest(id) = surface else {
            return None;
        };
        let key = (self.thread_key(cx)?, id.clone());
        if let Some(panel) = self.pull_requests.get(&key) {
            return Some(panel.clone());
        }
        let reference = surface.pull_request_ref()?;
        let thread_id = self.session.read(cx).surface_thread_id();
        let session = self.session.clone();
        let panel = cx.new(|cx| {
            let mut panel = PrDetail::new(session, reference, None, thread_id, window, cx);
            panel.embedded = true;
            panel
        });
        self.pull_requests.insert(key, panel.clone());
        Some(panel)
    }

    /// The saved tabs; a Terminal tab comes back only while the drawer still holds it.
    fn load(terminal: &Entity<TerminalDrawer>, cx: &mut App) -> HashMap<String, PanelState> {
        let saved = crate::settings::store::client_value(STATE_KEY, cx);
        let drawer = terminal.read(cx);
        saved
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| {
                let surfaces: Vec<Surface> = value["surfaces"]
                    .as_array()?
                    .iter()
                    .filter_map(|id| Surface::from_id(id.as_str()?))
                    .filter(|surface| match surface {
                        Surface::Terminal(id) => drawer.has_panel(key, id),
                        _ => true,
                    })
                    .collect();
                let active = value["activeSurfaceId"]
                    .as_str()
                    .and_then(Surface::from_id)
                    .filter(|surface| surfaces.contains(surface))
                    .or_else(|| surfaces.first().cloned());
                let preview = value["previewSurfaceId"]
                    .as_str()
                    .and_then(Surface::from_id)
                    .filter(|surface| surfaces.contains(surface));
                let trails = value["folderTrails"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(id, _)| surfaces.iter().any(|s| s.id() == id.as_str()))
                    .filter_map(|(id, trail)| Some((id.clone(), trail.as_str()?.to_owned())))
                    .collect();
                let state = PanelState {
                    open: value["isOpen"].as_bool().unwrap_or(false) && !surfaces.is_empty(),
                    maximized: false,
                    surfaces,
                    active,
                    preview,
                    trails,
                };
                Some((key.clone(), state))
            })
            .collect()
    }

    /// Saves the tabs when they changed; threads without tabs are left out.
    fn persist(&self, cx: &mut App) {
        let value: Map<String, Value> = self
            .threads
            .iter()
            .filter(|(_, state)| !state.surfaces.is_empty())
            .map(|(key, state)| {
                let mut value = serde_json::json!({
                    "isOpen": state.open,
                    "activeSurfaceId": state.active.as_ref().map(Surface::id),
                    "surfaces": state.surfaces.iter().map(Surface::id).collect::<Vec<_>>(),
                });
                if let Some(preview) = &state.preview {
                    value["previewSurfaceId"] = preview.id().into();
                }
                if !state.trails.is_empty() {
                    value["folderTrails"] = serde_json::json!(state.trails);
                }
                let state = value;
                (key.clone(), state)
            })
            .collect();
        let value = Value::Object(value);
        if crate::settings::store::client_value(STATE_KEY, cx) != value {
            crate::settings::store::set_client(vec![(STATE_KEY.into(), value)], cx);
        }
    }

    /// The thread whose panel shows: a thread, or the thread a draft becomes.
    fn thread_key(&self, cx: &App) -> Option<String> {
        self.session.read(cx).surface_thread_id()
    }

    fn state(&self, cx: &App) -> Option<&PanelState> {
        self.threads.get(&self.thread_key(cx)?)
    }

    /// The open panel's active tab is Files or a file.
    pub fn shows_files(&self, cx: &App) -> bool {
        self.state(cx).is_some_and(|state| {
            state.open && matches!(state.active, Some(Surface::Files | Surface::File(_)))
        })
    }

    pub fn is_open(&self, cx: &App) -> bool {
        self.state(cx).is_some_and(|state| state.open)
    }

    pub fn is_maximized(&self, cx: &App) -> bool {
        self.state(cx)
            .is_some_and(|state| state.open && state.maximized)
    }

    fn update_state(&mut self, cx: &mut Context<Self>, update: impl FnOnce(&mut PanelState)) {
        let Some(key) = self.thread_key(cx) else {
            return;
        };
        update(self.threads.entry(key).or_default());
        self.add_menu_open = false;
        self.persist(cx);
        self.sync(cx);
    }

    /// Shows the active surface and hides the rest: a hidden surface holds no subscription.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let (open, active) = self
            .state(cx)
            .map_or((false, None), |state| (state.open, state.active.clone()));
        let device = open && active == Some(Surface::Device);
        let diff = open && active == Some(Surface::Diff);
        if self.device.read(cx).surface != device {
            self.device.update(cx, |panel, cx| panel.show(device, cx));
        }
        self.diff
            .update(cx, |panel, cx| panel.set_visible(diff, cx));
        let side_chat = active
            .as_ref()
            .filter(|_| open)
            .and_then(Surface::thread_id);
        self.side_chat
            .take_if(|(thread, _)| side_chat.as_ref() != Some(thread));
        self.sync_lists(open.then_some(active.as_ref()).flatten(), cx);
        let target = active.filter(|_| open).and_then(|active| {
            let trail = self
                .state(cx)
                .and_then(|state| state.trails.get(active.id()).cloned());
            match &active {
                Surface::Files => Some(Target { path: None, trail }),
                Surface::File(_) => Some(Target {
                    path: active.file_path().map(str::to_owned),
                    trail,
                }),
                _ => None,
            }
        });
        self.files.update(cx, |panel, cx| panel.show(target, cx));
        cx.notify();
    }

    /// `toggleVisibility`.
    pub fn toggle(&mut self, cx: &mut Context<Self>) {
        // `floatPanelSurfaceOnClose`: closing the panel on a device keeps it over the chat.
        if self.showing_device(cx)
            && crate::device_panel::auto_floats(cx)
            && let Some((thread, device)) = self.device.read(cx).shown_device(cx)
        {
            cx.emit(RightPanelEvent::FloatDevice { thread, device });
        }
        self.update_state(cx, |state| {
            state.open = !state.open;
            if state.open && state.active.is_none() {
                state.active = state.surfaces.first().cloned();
            }
        });
    }

    fn showing_device(&self, cx: &App) -> bool {
        self.state(cx)
            .is_some_and(|state| state.open && state.active == Some(Surface::Device))
    }

    /// The device the open panel shows, which then does not float too.
    pub fn docked_device(&self, cx: &App) -> Option<(String, String)> {
        self.showing_device(cx)
            .then(|| self.device.read(cx).shown_device(cx))
            .flatten()
            .map(|(thread, device)| (thread, device.id))
    }

    /// `openDevice`: a device's tab, brought forward.
    pub fn open_device(&mut self, device: String, cx: &mut Context<Self>) {
        self.device.update(cx, |panel, cx| panel.choose(device, cx));
        self.open(Surface::Device, cx);
    }

    /// `rightPanel.toggleMaximized`.
    pub fn toggle_maximized(&mut self, cx: &mut Context<Self>) {
        if !self.is_open(cx) {
            return;
        }
        self.update_state(cx, |state| state.maximized = !state.maximized);
    }

    /// `open(ref, kind)`: activates the surface, adding its tab first.
    pub fn open(&mut self, surface: Surface, cx: &mut Context<Self>) {
        self.update_state(cx, |state| state.show(surface));
    }

    /// `openFile(path, tabMode)`: replaces the standalone tree and the preview tab.
    pub fn open_file(&mut self, path: &str, kept: bool, cx: &mut Context<Self>) {
        let path = path.trim_end_matches('/');
        if path.is_empty() || path == "." {
            self.open(Surface::Files, cx);
            return;
        }
        let surface = Surface::file(path);
        self.update_state(cx, |state| {
            state.surfaces.retain(|s| *s != Surface::Files);
            state.trails.remove("files");
            let existing = state.surfaces.contains(&surface);
            let preview = !kept && (!existing || state.preview.as_ref() == Some(&surface));
            if !existing {
                let slot = state
                    .preview
                    .as_ref()
                    .filter(|_| preview)
                    .and_then(|old| state.surfaces.iter().position(|s| s == old));
                match slot {
                    Some(index) => {
                        let old = std::mem::replace(&mut state.surfaces[index], surface.clone());
                        state.trails.remove(old.id());
                    }
                    None => state.surfaces.push(surface.clone()),
                }
            }
            if preview {
                state.preview = Some(surface.clone());
            } else if state.preview.as_ref() == Some(&surface) {
                state.preview = None;
            }
            state.trails.remove(surface.id());
            state.active = Some(surface);
            state.open = true;
        });
    }

    /// `keepFile`: a preview tab stays.
    fn keep_file(&mut self, surface: &Surface, cx: &mut Context<Self>) {
        if self.state(cx).and_then(|state| state.preview.as_ref()) == Some(surface) {
            self.update_state(cx, |state| state.preview = None);
        }
    }

    /// `navigateFolder`: the active file tab moves to a folder (`""` is the tree).
    fn navigate_folder(
        &mut self,
        path: &str,
        trail: &str,
        keep_source: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self
            .state(cx)
            .and_then(|state| state.active.clone())
            .filter(|active| matches!(active, Surface::Files | Surface::File(_)))
        else {
            return;
        };
        let target = if path.is_empty() {
            Surface::Files
        } else {
            Surface::file(path)
        };
        self.update_state(cx, |state| {
            let Some(index) = state.surfaces.iter().position(|s| *s == source) else {
                return;
            };
            let existing = state
                .surfaces
                .iter()
                .enumerate()
                .any(|(i, s)| i != index && *s == target);
            let surfaces = std::mem::take(&mut state.surfaces);
            state.surfaces = surfaces
                .into_iter()
                .enumerate()
                .flat_map(|(i, surface)| {
                    if i == index {
                        let mut kept = if keep_source { vec![surface] } else { vec![] };
                        if !existing {
                            kept.push(target.clone());
                        }
                        kept
                    } else if !existing && target != Surface::Files && surface == Surface::Files {
                        vec![]
                    } else {
                        vec![surface]
                    }
                })
                .collect();
            if !keep_source {
                state.trails.remove(source.id());
                if state.preview.as_ref() == Some(&source) {
                    state.preview = None;
                }
            }
            if !existing {
                if trail == path {
                    state.trails.remove(target.id());
                } else {
                    state
                        .trails
                        .insert(target.id().to_owned(), trail.to_owned());
                }
            }
            state.active = Some(target);
            state.open = true;
        });
    }

    fn launch(&mut self, launch: Launch, window: &mut Window, cx: &mut Context<Self>) {
        match launch {
            Launch::Files => self.open(Surface::Files, cx),
            Launch::Diff => self.open(Surface::Diff, cx),
            // `addDeviceSurface`.
            Launch::Device if self.device.read(cx).needs_setup(cx) => {
                cx.emit(RightPanelEvent::SetupDevices);
            }
            Launch::Device => self.open(Surface::Device, cx),
            // `addTerminalSurface`: the drawer starts the shell and reports the new tab.
            Launch::Terminal => self
                .terminal
                .update(cx, |drawer, cx| drawer.open_panel_terminal(window, cx)),
            Launch::PullRequest => {
                if let Some(reference) = self.thread_pull_request(cx) {
                    self.open_pull_request(&reference, cx);
                }
            }
            Launch::LinkedItems => self.open(Surface::LinkedItems, cx),
            Launch::Subagents => self.open(Surface::Subagents, cx),
            // Its tab opens once the fork is there.
            Launch::SideChat => {
                self.add_menu_open = false;
                self.session
                    .update(cx, |session, cx| session.start_side_chat(None, cx));
                cx.notify();
            }
        }
    }

    /// Activates a tab; a Terminal tab's active terminal takes focus.
    fn activate(&mut self, surface: Surface, window: &mut Window, cx: &mut Context<Self>) {
        self.update_state(cx, |state| state.active = Some(surface.clone()));
        self.focus_side_chat = matches!(surface, Surface::Thread(_));
        if let Surface::Terminal(id) = surface {
            self.terminal
                .update(cx, |drawer, cx| drawer.focus_panel(&id, window, cx));
        }
    }

    /// `diff.toggle`: closes the panel when Diff is showing, else opens Diff.
    pub fn toggle_diff(&mut self, cx: &mut Context<Self>) {
        let showing = self
            .state(cx)
            .is_some_and(|state| state.open && state.active == Some(Surface::Diff));
        if showing {
            self.update_state(cx, |state| state.open = false);
        } else {
            self.open(Surface::Diff, cx);
        }
    }

    /// A Terminal tab is confirmed first and leaves once its terminals have closed.
    pub fn close_surface(&mut self, surface: Surface, cx: &mut Context<Self>) {
        if let Surface::Terminal(id) = &surface {
            self.terminal
                .update(cx, |drawer, cx| drawer.request_close_surface(id, cx));
            return;
        }
        if let Some(chat) = surface.thread_id() {
            self.session
                .update(cx, |session, cx| session.discard_side_chat(&chat, cx));
        }
        self.remove_surface(&surface, cx);
    }

    fn remove_surface(&mut self, surface: &Surface, cx: &mut Context<Self>) {
        if let (Surface::PullRequest(id), Some(key)) = (surface, self.thread_key(cx)) {
            self.pull_requests.remove(&(key, id.clone()));
        }
        if let (Surface::Issue(id), Some(key)) = (surface, self.thread_key(cx)) {
            self.issues.remove(&(key, id.clone()));
        }
        if let (Surface::Attachment(id), Some(key)) = (surface, self.thread_key(cx)) {
            self.attachments.remove(&(key, id.clone()));
        }
        self.update_state(cx, |state| state.remove(surface));
    }

    /// `rightPanel.close`: closes the active tab.
    pub fn close_active(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self
            .state(cx)
            .filter(|s| s.open)
            .and_then(|s| s.active.clone())
        {
            self.close_surface(active, cx);
        }
    }

    pub fn width(&self, window: &Window, cx: &mut App) -> Pixels {
        let saved = self
            .thread_key(cx)
            .and_then(|key| {
                crate::settings::store::client_value(WIDTHS_KEY, cx)
                    .get(&key)
                    .and_then(Value::as_f64)
            })
            .map_or(DEFAULT_WIDTH, |width| width as f32);
        px(self
            .drag_width
            .unwrap_or(saved)
            .clamp(MIN_WIDTH, Self::max_width(window)))
    }

    /// `getPreviewPanelMaxWidth`: 70% of the window, leaving the chat column 360px.
    fn max_width(window: &Window) -> f32 {
        let viewport = f32::from(window.viewport_size().width);
        let sidebar = f32::from(crate::theme::sidebar_width(window));
        (viewport * MAX_FRACTION)
            .floor()
            .min(viewport - sidebar - SIBLING_MIN_WIDTH)
            .max(MIN_WIDTH)
    }

    fn on_handle_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let width = f32::from(self.width(window, cx));
        self.drag = Some((f32::from(event.position.x), width));
        cx.stop_propagation();
        cx.notify();
    }

    fn save_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let Some(key) = self.thread_key(cx) else {
            return;
        };
        let mut widths = crate::settings::store::client_value(WIDTHS_KEY, cx)
            .as_object()
            .cloned()
            .unwrap_or_else(Map::new);
        widths.insert(key, Value::from(width.round()));
        crate::settings::store::set_client(vec![(WIDTHS_KEY.into(), Value::Object(widths))], cx);
    }

    fn on_launcher_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keys = &event.keystroke;
        if keys.modifiers.control || keys.modifiers.alt || keys.modifiers.platform {
            return;
        }
        let available: Vec<usize> = (0..ACTIONS.len())
            .filter(|index| self.available(&ACTIONS[*index], cx))
            .filter(|index| self.offered(&ACTIONS[*index], cx))
            .collect();
        match keys.key.as_str() {
            "down" | "up" => {
                let position = self
                    .highlight
                    .and_then(|current| available.iter().position(|index| *index == current));
                let next = match (keys.key.as_str(), position) {
                    ("down", None) => 0,
                    ("down", Some(position)) => (position + 1) % available.len(),
                    (_, None) => available.len() - 1,
                    (_, Some(position)) => (position + available.len() - 1) % available.len(),
                };
                self.highlight = available.get(next).copied();
                cx.notify();
            }
            "enter" | "space" => {
                if let Some(launch) = self.highlight.and_then(|index| ACTIONS[index].surface) {
                    self.launch(launch, window, cx);
                }
            }
            key => {
                if let Some(action) = available
                    .iter()
                    .map(|index| &ACTIONS[*index])
                    .find(|action| action.shortcut.eq_ignore_ascii_case(key))
                    && let Some(launch) = action.surface
                {
                    self.launch(launch, window, cx);
                }
            }
        }
    }

    fn available(&self, action: &Action, cx: &App) -> bool {
        match action.surface {
            Some(Launch::Device) => self.session.read(cx).surface_thread_id().is_some(),
            Some(Launch::Diff) => true,
            Some(Launch::Files) => self.files.read(cx).workspace(cx).is_some(),
            Some(Launch::Terminal) => self.terminal.read(cx).available(cx),
            Some(Launch::PullRequest) => self.thread_pull_request(cx).is_some(),
            Some(Launch::LinkedItems) => {
                matches!(self.session.read(cx).selection, Selection::Thread(_))
            }
            Some(Launch::Subagents) => self.has_subagents(cx),
            Some(Launch::SideChat) => self.session.read(cx).side_chat_blocked(cx).is_none(),
            None => false,
        }
    }

    /// `threadPullRequestPanelTarget`: the newest open linked pull request, else the last
    /// updated one, else the branch's.
    fn thread_pull_request(&self, cx: &App) -> Option<PrRef> {
        let session = self.session.read(cx);
        let Selection::Thread(id) = &session.selection else {
            return None;
        };
        let thread = session.shell.threads.get(id)?;
        let set = |name: &str| thread.extra.get(name).filter(|link| !link.is_null());
        let link = crate::pr_detail::current_link(thread)
            .or_else(|| set("linkedPullRequest"))
            .or_else(|| set("branchPullRequest"))?;
        PrRef::from_url(&thread.project_id, link["url"].as_str()?)
    }

    /// The tab of one surface (`RightPanelTab`): `h-6 rounded-md pl-1.5 pr-2 text-xs`, its icon
    /// turning into the close button while the tab is hovered.
    fn tab(
        &self,
        surface: Surface,
        active: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut tint = None;
        let mut dot = None;
        let (glyph, title): (&str, SharedString) = match &surface {
            Surface::Diff => ("file-diff", "Diff".into()),
            Surface::Files => ("files", "Files".into()),
            Surface::LinkedItems => ("link-2", "Linked items".into()),
            Surface::Subagents => {
                dot = self.subagents_dot(theme, cx);
                ("bot", "Subagents".into())
            }
            Surface::File(_) => {
                let path = surface.file_path().unwrap_or_default();
                let (glyph, light, dark) = crate::file_icons::file_icon(path);
                tint = Some(gpui_kit::rgb(if theme.is_dark() { dark } else { light }).into());
                (glyph, crate::files::model::name_of(path).to_owned().into())
            }
            Surface::Attachment(id) => {
                let name = self
                    .attachment(id, cx)
                    .map(|preview| preview.read(cx).item.name.clone())
                    .unwrap_or_default();
                let (glyph, light, dark) = crate::file_icons::file_icon(&name);
                tint = Some(gpui_kit::rgb(if theme.is_dark() { dark } else { light }).into());
                (glyph, name.into())
            }
            Surface::Thread(_) => {
                let threads = &self.session.read(cx).shell.threads;
                let chat = surface.thread_id().and_then(|id| threads.get(&id));
                // `sideChatTabState`; what waits on the user is `--info`.
                dot = chat.and_then(|chat| match ThreadIndicator::of(chat) {
                    ThreadIndicator::Approval | ThreadIndicator::Input => {
                        Some(gpui_kit::rgb(INFO).into())
                    }
                    ThreadIndicator::Preparing | ThreadIndicator::Working => {
                        Some(theme.muted_foreground)
                    }
                    _ => None,
                });
                match chat {
                    Some(chat) if !chat.is_side_chat() => (
                        "bot",
                        crate::subagents::logic::display_title(&chat.title).into(),
                    ),
                    Some(chat) => ("messages-square", chat.title.clone().into()),
                    None => ("messages-square", "Side chat".into()),
                }
            }
            Surface::Device => (
                self.device.read(cx).platform_icon(cx),
                self.device
                    .read(cx)
                    .tab_title(cx)
                    .unwrap_or_else(|| "Device".into()),
            ),
            Surface::Terminal(id) => (
                "square-terminal",
                self.terminal.read(cx).panel_title(id, cx),
            ),
            Surface::Issue(id) => {
                let state = self
                    .thread_key(cx)
                    .and_then(|key| self.issues.get(&(key, id.clone())))
                    .and_then(|panel| panel.read(cx).state_glyph(theme));
                let glyph = state.map_or("circle-dot", |(glyph, ink)| {
                    tint = Some(ink);
                    glyph
                });
                let issue = surface.issue_ref().unwrap_or_default();
                let key = issue["key"].as_str().unwrap_or_default();
                // A git host numbers its issues; other trackers name them.
                let numbered = key.bytes().all(|byte| byte.is_ascii_digit());
                let title = if numbered { format!("#{key}") } else { key.to_owned() };
                (glyph, title.into())
            }
            // `PullRequestSurfaceIcon`: the state's glyph once read, else a muted one.
            Surface::PullRequest(id) => {
                let shown = self
                    .thread_key(cx)
                    .and_then(|key| self.pull_requests.get(&(key, id.clone())))
                    .filter(|panel| panel.read(cx).is_read());
                let glyph = match shown {
                    Some(panel) => {
                        let (glyph, ink) = panel.read(cx).state_glyph(theme);
                        tint = Some(ink);
                        glyph
                    }
                    None => "git-pull-request",
                };
                let number = surface
                    .pull_request_ref()
                    .map(|reference| reference.number)
                    .unwrap_or_default();
                (glyph, format!("#{number}").into())
            }
        };
        let preview = self.state(cx).and_then(|state| state.preview.as_ref()) == Some(&surface);
        let group: SharedString = format!("right-panel-tab-{surface:?}").into();
        let hover = theme.accent.opacity(0.6);
        let foreground = theme.foreground;
        let close_label: SharedString = format!("Close {title}").into();
        div()
            .id(SharedString::from(format!("tab-{surface:?}")))
            .group(group.clone())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .h(px(24.))
            .max_w(px(144.))
            .pl(px(6.))
            .pr(px(8.))
            .rounded(px(6.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .map(|tab| {
                if active {
                    tab.bg(theme.accent).text_color(theme.foreground)
                } else {
                    tab.text_color(theme.muted_foreground)
                        .hover(move |style| style.bg(hover).text_color(foreground))
                }
            })
            .on_click(cx.listener({
                let surface = surface.clone();
                move |this, event: &gpui_kit::ClickEvent, window, cx| {
                    if event.click_count() >= 2 && !event.modifiers().shift {
                        this.keep_file(&surface, cx);
                    }
                    this.activate(surface.clone(), window, cx);
                }
            }))
            .child(
                div()
                    .id(SharedString::from(format!("close-{surface:?}")))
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
                            .relative()
                            .group_hover(group.clone(), Styled::invisible)
                            .child(
                                icon(glyph, px(12.), gpui_kit::transparent_black()).text_color(
                                    tint.unwrap_or(if active {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    }),
                                ),
                            )
                            .children(dot.map(|ink| {
                                div()
                                    .absolute()
                                    .top(px(-2.))
                                    .right(px(-2.))
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(ink)
                            })),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(2.))
                            .left(px(2.))
                            .invisible()
                            .group_hover(group, Styled::visible)
                            .child(icon("x", px(12.), theme.foreground)),
                    )
                    // GPUI keeps a tooltip up while the pointer is inside its trigger, even
                    // under a dialog opened from the keyboard; the web's closes with the dialog.
                    .when(!self.modal_open, |close| close.tooltip(tip(close_label)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_surface(surface.clone(), cx);
                    })),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(preview, Styled::italic)
                    .child(title),
            )
            .into_any_element()
    }

    /// The add-surface menu (`MenuPopup` with `SurfaceMenuItem`s).
    fn add_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let rows = ACTIONS
            .iter()
            .enumerate()
            .filter(|(_, action)| self.offered(action, cx))
            .map(|(index, action)| {
                let available = self.available(action, cx);
                let surface = action.surface;
                let hover = theme.accent;
                div()
                    .id(("add-surface", index))
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(28.))
                    .px_2()
                    .rounded(px(4.))
                    .text_sm()
                    .text_color(theme.foreground)
                    .when(!available, |row| row.opacity(0.64))
                    .when(available, |row| {
                        row.cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(launch) = surface {
                                    this.launch(launch, window, cx);
                                }
                            }))
                    })
                    .when(!available, |row| row.tooltip(tip(self.reason(action, cx))))
                    .child(icon(
                        action.icon,
                        px(16.),
                        theme.muted_foreground.opacity(0.8),
                    ))
                    .child(div().flex_1().min_w_0().truncate().child(action.label))
                    .child(
                        div()
                            .ml_auto()
                            .pl_4()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.secondary_label)
                            .child(action.shortcut),
                    )
            });
        popup(theme)
            .id("add-surface-menu")
            .min_w(px(160.))
            .p_1()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_add_trigger {
                    this.add_menu_open = false;
                    cx.notify();
                }
            }))
            .children(rows)
            .into_any_element()
    }

    fn reason(&self, action: &Action, cx: &App) -> &'static str {
        match action.surface {
            Some(Launch::SideChat) => self.session.read(cx).side_chat_blocked(cx),
            _ => None,
        }
        .unwrap_or(action.reason)
    }

    /// Subagents is listed only for a thread the server has (`isServerThread`), not a draft.
    fn offered(&self, action: &Action, cx: &App) -> bool {
        let session = self.session.read(cx);
        match action.label {
            "Subagents" => matches!(session.selection, Selection::Thread(_)),
            "Side chat" => session.side_chats_offered(),
            _ => true,
        }
    }

    /// `RightPanelEmptyState`.
    fn launcher(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let hover = theme.accent.opacity(0.6);
        let rows = ACTIONS
            .iter()
            .enumerate()
            .filter(|(_, action)| self.offered(action, cx))
            .map(|(index, action)| {
                let available = self.available(action, cx);
                let surface = action.surface;
                let highlighted = self.highlight == Some(index);
                div()
                    .id(("surface", index))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(32.))
                    .px(px(10.))
                    .rounded(RADIUS)
                    .text_sm()
                    .text_color(theme.foreground)
                    .when(!available, |row| {
                        row.opacity(0.5).tooltip(tip(self.reason(action, cx)))
                    })
                    .when(available, |row| {
                        row.cursor_pointer()
                            .when(highlighted, |row| row.bg(hover))
                            .hover(move |style| style.bg(hover))
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                if *hovered {
                                    this.highlight = Some(index);
                                } else if this.highlight == Some(index) {
                                    this.highlight = None;
                                }
                                cx.notify();
                            }))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(launch) = surface {
                                    this.launch(launch, window, cx);
                                }
                            }))
                    })
                    .child(icon(action.icon, px(16.), theme.foreground))
                    .child(div().flex_1().min_w_0().truncate().child(action.label))
                    .child(kbd(action.shortcut, theme))
            });
        div()
            .id("surface-launcher")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.on_launcher_key(event, window, cx);
            }))
            .flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .px(px(24.))
            .pb(TOPBAR_HEIGHT)
            .child(
                div()
                    .w_full()
                    .max_w(px(320.))
                    .py(px(24.))
                    .child(
                        div()
                            .mb(px(12.))
                            .text_center()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child("Open a surface"),
                    )
                    .child(div().flex().flex_col().gap(px(2.)).children(rows)),
            )
            .into_any_element()
    }

    /// `WorkspaceTitlebarControls` with `PanelLayoutControls`: maximize, terminal, right panel.
    fn controls(&self, maximized: bool, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let hover = theme.accent;
        let glyph = theme.foreground.opacity(0.8);
        let toggle = |id: &'static str, name: &'static str, pressed: bool, color| {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.))
                .rounded(RADIUS)
                .when(pressed, |button| button.bg(hover))
                .child(icon(name, px(16.), color))
        };
        let maximize_label = if maximized {
            "Restore panel size"
        } else {
            "Maximize panel"
        };
        let maximize_tip =
            match crate::keybindings::shortcut("rightPanel.toggleMaximized", "mod+alt+e", cx) {
                Some(spec) => format!("{maximize_label} ({})", crate::keybindings::label(&spec)),
                None => maximize_label.to_owned(),
            };
        let terminal_tip = if self.terminal_available {
            format!(
                "Toggle terminal drawer ({})",
                crate::terminal::drawer::shortcut_label("Mod+J")
            )
        } else {
            "Terminal drawer is unavailable".to_owned()
        };
        let panel_tip = toggle_label(cx);
        let available = self.terminal_available;
        div()
            .absolute()
            .top_0()
            .right(px(13.))
            .h(TOPBAR_HEIGHT)
            .flex()
            .items_center()
            .gap_1()
            .child(
                toggle(
                    "toggle-maximize",
                    if maximized {
                        "minimize-2"
                    } else {
                        "maximize-2"
                    },
                    maximized,
                    glyph,
                )
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .tooltip(tip(maximize_tip))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_maximized(cx))),
            )
            .child(
                toggle(
                    "toggle-terminal",
                    "panel-bottom",
                    self.terminal_open,
                    if available {
                        glyph
                    } else {
                        theme.muted_foreground
                    },
                )
                .tooltip(tip(terminal_tip))
                .when(available, |button| {
                    button
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::terminal::drawer::ToggleTerminal),
                                cx,
                            );
                        })
                }),
            )
            .child(
                toggle("toggle-right-panel", "panel-right", true, glyph)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .tooltip(tip(panel_tip))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(cx))),
            )
            .into_any_element()
    }
}

impl Render for RightPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let state = self.state(cx).cloned().unwrap_or_default();
        if self.drag.is_some() {
            let entity = cx.entity();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                entity.update(cx, |this, cx| {
                    if let Some((start_x, start_width)) = this.drag {
                        let next = (start_width + (start_x - f32::from(event.position.x)))
                            .clamp(MIN_WIDTH, Self::max_width(window));
                        this.drag_width = Some(next);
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
                    if let (Some((_, start)), Some(next)) =
                        (this.drag.take(), this.drag_width.take())
                        && (next - start).abs() >= 0.5
                    {
                        this.save_width(next, cx);
                    }
                    cx.notify();
                });
            });
        }
        let add_trigger = div()
            .relative()
            .flex_none()
            .child(
                div()
                    .id("add-surface")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .rounded(RADIUS)
                    .cursor_pointer()
                    .when(self.add_menu_open, |button| button.bg(theme.accent))
                    .hover(|style| style.bg(theme.accent))
                    .child(icon("plus", px(14.), theme.muted_foreground))
                    .when(!self.add_menu_open, |button| {
                        button.tooltip(tip(
                            match crate::keybindings::shortcut("rightPanel.new", "mod+t", cx) {
                                Some(spec) => format!(
                                    "Add panel surface ({})",
                                    crate::keybindings::label(&spec)
                                ),
                                None => "Add panel surface".to_owned(),
                            },
                        ))
                    })
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        this.over_add_trigger = *hovered;
                        cx.notify();
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.add_menu_open = !this.add_menu_open;
                        cx.notify();
                    })),
            )
            .children(self.add_menu_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(px(30.))
                        .left_0()
                        .child(self.add_menu(&theme, cx)),
                )
                .with_priority(1)
            }));
        let tabs = div()
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(TOPBAR_HEIGHT)
            .pl_2()
            .pr(px(112.))
            .children(
                state
                    .surfaces
                    .iter()
                    .map(|surface| {
                        let active = state.active.as_ref() == Some(surface);
                        self.tab(surface.clone(), active, &theme, cx)
                    })
                    .collect::<Vec<_>>(),
            )
            .child(add_trigger)
            .child(self.controls(state.maximized, &theme, cx));
        let body = match &state.active {
            Some(surface @ Surface::PullRequest(_)) => self
                .pull_request_panel(surface, window, cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            Some(surface @ Surface::Issue(_)) => self
                .issue_panel(surface, window, cx)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            Some(Surface::Attachment(id)) => self.attachment(id, cx).map_or_else(
                || div().into_any_element(),
                |preview| preview.clone().into_any_element(),
            ),
            Some(surface @ Surface::Thread(_)) => surface.thread_id().map_or_else(
                || div().into_any_element(),
                |thread| self.side_chat_pane(thread, window, cx).into_any_element(),
            ),
            Some(Surface::LinkedItems) => self.linked_items.clone().map_or_else(
                || div().into_any_element(),
                IntoElement::into_any_element,
            ),
            Some(Surface::Subagents) => self.subagents.clone().map_or_else(
                || div().into_any_element(),
                IntoElement::into_any_element,
            ),
            Some(Surface::Diff) => self.diff.clone().into_any_element(),
            Some(Surface::Device) => self.device.clone().into_any_element(),
            Some(Surface::Files | Surface::File(_)) => self.files.clone().into_any_element(),
            Some(Surface::Terminal(id)) => self
                .terminal
                .update(cx, |drawer, cx| drawer.render_panel(id, window, cx)),
            None => self.launcher(&theme, cx),
        };
        div()
            .id("right-panel")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(tabs)
            .child(
                div().relative().flex().flex_col().flex_1().min_h_0().child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .flex()
                        .flex_col()
                        .child(body),
                ),
            )
            // The invisible resize strip over the left border.
            .when(!state.maximized, |panel| {
                panel.child(
                    div()
                        .id("right-panel-resize")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(-3.))
                        .w(px(6.))
                        .cursor_col_resize()
                        .on_mouse_down(MouseButton::Left, cx.listener(Self::on_handle_down)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_request_links_become_tabs_that_survive_a_reload() {
        let link = "https://GitHub.com/acme/widgets/pull/7#discussion_r1";
        let github = PrRef::from_url("p 1", link).expect("github");
        assert_eq!(
            (
                github.host.as_deref(),
                github.repository.as_str(),
                github.number
            ),
            (Some("github.com"), "acme/widgets", 7)
        );
        let link = "https://gitlab.example/a/b/c/-/merge_requests/12?x=1";
        let gitlab = PrRef::from_url("p", link).expect("gitlab");
        assert_eq!((gitlab.repository.as_str(), gitlab.number), ("a/b/c", 12));
        assert!(PrRef::from_url("p", "https://github.com/acme/widgets/issues/7").is_none());

        let surface = Surface::pull_request(&github);
        assert_eq!(
            surface.id(),
            "pull-request:p%201:github.com:acme%2Fwidgets:7"
        );
        let restored = Surface::from_id(surface.id()).expect("restored");
        assert_eq!(restored.pull_request_ref(), Some(github));
    }
}
