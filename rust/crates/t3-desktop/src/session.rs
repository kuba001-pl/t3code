//! The app's connection to one T3 server and the state views read: pairing, the socket's
//! health, the provider catalog, the shell (projects and threads) and the open thread.
//!
//! Two entities, so a streamed token repaints only the timeline: [`Session`] (connection,
//! config, shell, selection) and [`ThreadModel`] (the open thread's detail and list state).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use gpui_kit::{
    App, AppContext, Context, Entity, EventEmitter, FollowMode, ListAlignment, ListOffset,
    ListState, SharedString, Task, px,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use t3_client::store::{NeedsResync, RowsChange, ShellState, ThreadChange, ThreadDetail};
use t3_client::t3_protocol::commands::{
    Command, InitialMessage, MessageDispatch, RuntimeRequestRespond, ThreadLaunch,
    WorkspaceStrategy,
};
use t3_client::t3_protocol::common::{
    ApprovalDecision, ChatAttachment, CreationSource, InteractionMode, ModelSelection, ProjectId,
    RunId, RuntimeMode, ThreadId, new_id,
};
use t3_client::t3_protocol::config::{ServerConfigEvent, ServerProvider};
use t3_client::t3_protocol::http::parse_pairing_url;
use t3_client::t3_protocol::serde_util::Extra;
use t3_client::t3_protocol::shell::{ShellStreamItem, ThreadShell};
use t3_client::t3_protocol::thread::{ThreadSnapshot, ThreadStreamItem, TurnItemBody};
use t3_client::{
    CallError, Client, ConnectError, ConnectOptions, ConnectionStatus, ResumeCursor, StreamEvent,
    ThreadSubscribeOptions, http,
};
use tokio::sync::watch;
use url::Url;

mod arrange;
mod hosted;
pub mod rewind;
pub mod side_chat;
pub mod triage;

use crate::attachments::Attachment;
use crate::bridge::{self, Batch, Pump};
use crate::credentials::{self, SavedServer};
use crate::thread_list::Group;
use crate::timeline::{self, Row, Timeline};
pub use arrange::DropStep;

/// The web app waits this long before it calls a dropped socket "reconnecting".
const RECONNECT_WARNING_GRACE: Duration = Duration::from_secs(2);
/// A command lost with its socket is re-sent (same command id) at most this often
/// (`commands.ts` `MAX_LOST_TRANSPORT_RESENDS`).
const MAX_LOST_TRANSPORT_RESENDS: usize = 2;
/// Stop ignores repeat presses for the run it is stopping this long (`STOP_PENDING_MAX_MS`).
const STOP_PENDING_MAX: Duration = Duration::from_secs(10);
/// `acceptTextDeltas` is dropped after this many deltas failed to line up (`threads.ts`).
const MAX_DELTA_MISMATCHES: u8 = 2;

#[derive(Debug, Clone, PartialEq)]
pub enum Connection {
    /// No credential yet, or the saved one was refused.
    Pairing {
        error: Option<SharedString>,
        busy: bool,
    },
    Connecting,
    Connected,
    /// The socket dropped; the client retries and resubscribes.
    Reconnecting,
    /// The connection could not be made or was given up.
    Failed(SharedString),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Selection {
    None,
    Thread(ThreadId),
    /// A new thread in this project; it is created by the first send.
    Draft {
        project: ProjectId,
        /// The thread it becomes, so its terminal and device sessions carry over
        /// (`draftThread.threadId`).
        id: ThreadId,
    },
}

/// What an unsent new thread keeps besides its text (`DraftSessionState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftHome {
    pub project: ProjectId,
    pub group: Option<Group>,
    pub created_at: i64,
}

/// Emitted when the open thread changes, so the composer can reset.
pub struct SelectionChanged;

/// A message from the composer. `text` is what the user typed, which can be nothing when there
/// are attachments.
#[derive(Clone)]
pub struct Outgoing {
    pub text: String,
    pub context: Option<Value>,
    pub attachments: Vec<Attachment>,
    /// The record of the response it replies to, which `context` holds too.
    pub reply: Option<Value>,
    /// Starts a fresh provider session (`/clear`).
    pub fresh: bool,
}

impl Outgoing {
    fn body(&self) -> String {
        let text = if self.text.is_empty() {
            crate::attachments::BOOTSTRAP_PROMPT
        } else {
            &self.text
        };
        match &self.reply {
            Some(record) => crate::reply::with_reference(text, record),
            None => text.to_owned(),
        }
    }

    fn wire(&self) -> Vec<ChatAttachment> {
        self.attachments
            .iter()
            .filter_map(Attachment::wire)
            .collect()
    }
}

/// A send failed after the composer cleared its text: put `message` back into the draft of
/// `selection`.
pub struct DraftRestored {
    pub selection: Selection,
    pub message: Outgoing,
    pub focus: bool,
}

/// The app's session, for renderers that have only `App` (message chips).
pub struct SessionHandle(pub Entity<Session>);

#[derive(Clone, PartialEq)]
pub struct PrObservation {
    pub state: String,
    /// Absent from an answer: the link's snapshot then decides.
    pub is_draft: Option<bool>,
}

impl gpui_kit::Global for SessionHandle {}

pub struct Session {
    pub connection: Connection,
    pub server_url: Option<SharedString>,
    /// The main session, when this one shows a thread beside it ([`Session::hosted`]).
    host: Option<Entity<Session>>,
    client: Option<Client>,
    /// The server origin and bearer token, for HTTP and WebSocket media (device frames).
    media: Option<(Url, String)>,
    pub providers: Vec<ServerProvider>,
    /// The server's environment label, shown on every sidebar card.
    pub environment_label: Option<String>,
    /// The server's environment id and advertised capabilities (`config.environment`).
    pub environment_id: Option<String>,
    pub capabilities: Option<t3_client::t3_protocol::http::EnvironmentCapabilities>,
    /// The server's resolved keybindings (defaults merged with the user's overrides).
    pub keybindings: Option<Vec<Value>>,
    /// `settings.favorites` as `(provider instance, model slug)`, in the order they were added.
    pub favorites: Vec<(String, String)>,
    /// `sharedPullRequestSummaryAtom` in miniature: the state each pull request URL last
    /// answered with (list or detail, not branch status), which tints a thread's link badge.
    pub observed_prs: HashMap<String, PrObservation>,
    /// The state of each thread's first linked issue, by [`issue_key`]; `None` until it answers.
    issue_states: HashMap<String, Option<Value>>,
    /// Project favicons being fetched, by `project_icon::favicon_key`.
    favicon_loading: HashSet<String>,
    /// `settings.snoozePresets`, when the server sent them (else the defaults apply).
    pub snooze_presets: Option<Value>,
    /// The server's whole settings document (`settings` on the config stream).
    pub server_settings: Value,
    /// The last config snapshot as JSON (version, paths, auth, observability...).
    pub server_config: Value,
    /// `config.newProjectsRoot` (where "New project" creates folders) and
    /// `settings.addProjectBaseDirectory` (where "Local folder" starts browsing).
    pub new_projects_root: Option<String>,
    pub add_project_base_directory: Option<String>,
    /// The sidebar footer's undo notice (`useThreadUndoNotice`).
    pub undo: Option<UndoNotice>,
    /// mod+z undoes the notice even from a text field until another key is pressed.
    pub undo_claims_shortcut: bool,
    /// The worktree (if any) and branch the next draft starts on, taken by the branch toolbar.
    pub draft_seed: Option<(Option<String>, String)>,
    /// The thread group the open draft's thread joins ("New thread in group").
    pub draft_group: Option<Group>,
    pub shell: ShellState,
    /// Bumped whenever `shell` changes, so views can skip unrelated notifications.
    pub shell_version: u64,
    /// Bumped whenever `providers` or `environment_label` change.
    pub config_version: u64,
    pub selection: Selection,
    /// When the open draft was started, in milliseconds.
    draft_created: i64,
    pub page: Page,
    pub thread: Entity<ThreadModel>,
    /// The permission mode a new thread starts in (the draft's "Full access" control).
    /// The permission mode picked in each composer, until it changes again.
    pub picked_modes: HashMap<Selection, RuntimeMode>,
    /// Where a new thread runs (the draft's branch toolbar): the checkout on its branch, or a
    /// new worktree from a base ref.
    pub draft_workspace: WorkspaceStrategy,
    /// The last failed action, shown until the next one.
    pub notice: Option<SharedString>,
    /// Approvals and questions answered (or being answered) this connection; their buttons are
    /// disabled so one click sends one response (`respondingRequestIds`).
    pub responding: HashSet<String>,
    /// "Edit from here" on its way.
    pub rewinding: Option<rewind::Rewinding>,
    /// The composer's text links a triage playbook.
    pub triage_draft: bool,
    /// The run Stop is stopping, so repeat presses send nothing until it ends or times out.
    interrupting: Option<(RunId, Task<()>)>,
    /// The socket has been reconnecting longer than the grace period.
    pub reconnect_warning: bool,
    reconnect_timer: Option<Task<()>>,
    /// The thread whose "opened" visit waits for its shell row, and the last visit sent.
    open_visit: Option<ThreadId>,
    last_visit: Option<(ThreadId, String)>,
    side_chat: Option<side_chat::Starting>,
    /// Dropped on disconnect, which ends commands still waiting for a reconnect to re-send.
    epoch: watch::Sender<()>,
    /// Connection-lifetime work; dropping it unsubscribes.
    config_stream: Option<Pump>,
    shell_stream: Option<(Pump, Task<()>)>,
    connection_tasks: Vec<Task<()>>,
}

/// An empty state's Add project button: the workspace opens the palette's Add project view.
pub struct OpenAddProject;

/// Opens settings on a page path (`/settings/...`), from the sidebar footer and the palette.
pub struct OpenSettings(pub &'static str);

/// Opens the Projects settings on one project (`openProjectSettings`).
pub struct OpenProjectSettings(pub ProjectId);

/// The main column's page: the chat (a thread or a draft) or a utility page the sidebar footer
/// opens (`/issues`, `/pull-requests`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Chat,
    Issues,
    PullRequests,
    Workflows,
}

impl EventEmitter<OpenSettings> for Session {}
impl EventEmitter<OpenProjectSettings> for Session {}

/// The sidebar footer's Usage button (`/usage`).
pub struct OpenUsage;
impl EventEmitter<OpenUsage> for Session {}

/// A pull request link clicked with `pullRequestLinksOpenInApp` on: the workspace shows it in
/// the thread's right panel (`openChangeRequest`).
pub struct OpenPullRequest {
    pub thread_id: ThreadId,
    pub url: String,
}

impl EventEmitter<OpenPullRequest> for Session {}

/// A sidebar badge for linked items: the workspace opens the thread's Linked items tab.
pub struct OpenLinkedItems(pub ThreadId);

impl EventEmitter<OpenLinkedItems> for Session {}

/// A thread's "Open run": the workspace shows the workflow run the thread is a step of.
pub struct OpenWorkflowRun(pub String);

impl EventEmitter<OpenWorkflowRun> for Session {}

/// A snooze menu's "Custom…": the workspace opens the custom snooze dialog for these threads.
pub struct RequestCustomSnooze(pub Vec<ThreadId>);

impl EventEmitter<RequestCustomSnooze> for Session {}

/// Opens "Share with guest" for a thread (`openGuestShareDialog`).
pub struct RequestGuestShare(pub ThreadId);

impl EventEmitter<RequestGuestShare> for Session {}

/// Opens the dialog that adds a thread to a group, or edits a group.
pub struct RequestThreadGroup(pub crate::thread_groups::Request);

impl EventEmitter<RequestThreadGroup> for Session {}

/// Opens "Move thread to project" (`openThreadWorkspaceDialog`).
pub struct RequestThreadMove(pub ThreadId);

impl EventEmitter<RequestThreadMove> for Session {}

/// Opens "Continue on another machine" (`openThreadHandoffDialog`).
pub struct RequestThreadHandoff(pub ThreadId);

impl EventEmitter<RequestThreadHandoff> for Session {}

#[derive(Clone, Copy)]
pub enum ThreadExit {
    Unpin,
    Archive,
    Delete,
}

/// Unpins, archives or deletes threads, after asking when the matching `confirmThread*`
/// setting is on. `group` names the group they were picked through.
pub struct RequestThreadExit {
    pub exit: ThreadExit,
    pub group: Option<String>,
    pub threads: Vec<ThreadId>,
}

impl RequestThreadExit {
    pub fn one(exit: ThreadExit, thread: ThreadId) -> Self {
        Self {
            exit,
            group: None,
            threads: vec![thread],
        }
    }
}

impl EventEmitter<RequestThreadExit> for Session {}

impl EventEmitter<SelectionChanged> for Session {}
impl EventEmitter<OpenAddProject> for Session {}
impl EventEmitter<DraftRestored> for Session {}
impl EventEmitter<crate::attachment_view::OpenAttachments> for Session {}
impl EventEmitter<crate::attachment_view::AttachFile> for Session {}

impl Session {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut session = Self::disconnected(cx);
        if let Some(saved) = credentials::load() {
            session.connect(saved, cx);
        }
        session
    }

    fn disconnected(cx: &mut Context<Self>) -> Self {
        let thread = cx.new(|_| ThreadModel::new());
        cx.observe(&thread, |this, _, cx| this.follow_rewind(cx))
            .detach();
        Self {
            connection: Connection::Pairing {
                error: None,
                busy: false,
            },
            server_url: None,
            host: None,
            client: None,
            favicon_loading: HashSet::new(),
            media: None,
            providers: Vec::new(),
            environment_label: None,
            environment_id: None,
            capabilities: None,
            keybindings: None,
            favorites: Vec::new(),
            observed_prs: HashMap::new(),
            issue_states: HashMap::new(),
            snooze_presets: None,
            server_settings: Value::Null,
            server_config: Value::Null,
            new_projects_root: None,
            add_project_base_directory: None,
            undo: None,
            undo_claims_shortcut: false,
            draft_seed: None,
            draft_group: None,
            shell: ShellState::default(),
            shell_version: 0,
            config_version: 0,
            selection: Selection::None,
            draft_created: 0,
            page: Page::Chat,
            thread,
            picked_modes: HashMap::new(),
            draft_workspace: WorkspaceStrategy::Root { branch: None },
            notice: None,
            responding: HashSet::new(),
            rewinding: None,
            triage_draft: false,
            interrupting: None,
            reconnect_warning: false,
            reconnect_timer: None,
            open_visit: None,
            last_visit: None,
            side_chat: None,
            epoch: watch::channel(()).0,
            config_stream: None,
            shell_stream: None,
            connection_tasks: Vec::new(),
        }
    }

    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    /// Whether the server runs on this computer, so it can read the paths this app sees.
    pub fn is_local(&self) -> bool {
        self.server_url
            .as_ref()
            .and_then(|url| Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| crate::settings::pages::connections::is_local_loopback(&host))
    }

    pub fn media(&self) -> Option<&(Url, String)> {
        self.media.as_ref()
    }

    /// Pairs with `pairing` (a pairing link, or a bare code with `url`), saves the credential,
    /// and connects.
    pub fn pair(&mut self, url: String, pairing: String, cx: &mut Context<Self>) {
        if matches!(self.connection, Connection::Pairing { busy: true, .. }) {
            return;
        }
        let pairing = pairing.trim().to_owned();
        let (base, credential) = match parse_pairing_url(&pairing) {
            Some((link_base, credential)) if url.trim().is_empty() => (link_base, credential),
            Some((_, credential)) => (url.trim().to_owned(), credential),
            None => (url.trim().to_owned(), pairing),
        };
        let base = match Url::parse(&base) {
            Ok(base) if !credential.is_empty() => base,
            _ => {
                self.connection = Connection::Pairing {
                    error: Some(if credential.is_empty() {
                        "Enter a pairing token to continue.".into()
                    } else {
                        "Enter the server URL, or paste a pairing link.".into()
                    }),
                    busy: false,
                };
                cx.notify();
                return;
            }
        };
        self.connection = Connection::Pairing {
            error: None,
            busy: true,
        };
        cx.notify();
        let request = bridge::spawn({
            let base = base.clone();
            async move { http::pair(&base, &credential, Some("T3 Code desktop")).await }
        });
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(issued)) => {
                    let saved = SavedServer {
                        url: base.to_string(),
                        token: issued.access_token,
                        label: None,
                    };
                    if let Err(error) = credentials::save(&saved) {
                        this.notice =
                            Some(format!("Could not save the credential: {error}").into());
                    }
                    this.connect(saved, cx);
                }
                Some(Err(error)) => {
                    this.connection = Connection::Pairing {
                        error: Some(pairing_error(&error).into()),
                        busy: false,
                    };
                    cx.notify();
                }
                None => {}
            });
        })
        .detach();
    }

    pub fn connect(&mut self, saved: SavedServer, cx: &mut Context<Self>) {
        self.disconnect(cx);
        let Ok(base) = Url::parse(&saved.url) else {
            credentials::clear();
            return;
        };
        self.server_url = Some(saved.url.clone().into());
        self.media = Some((base.clone(), saved.token.clone()));
        self.connection = Connection::Connecting;
        cx.notify();
        let options = ConnectOptions::new(base, Some(saved.token.clone()));
        let connecting = bridge::spawn(Client::connect(options));
        self.connection_tasks.push(cx.spawn(async move |this, cx| {
            let result = connecting.await;
            let _ = this.update(cx, |this, cx| match result {
                Some(Ok(client)) => this.connected(client, cx),
                Some(Err(ConnectError::Rejected { status: 401, .. })) => {
                    credentials::clear();
                    this.connection = Connection::Pairing {
                        error: Some("The saved credential was refused. Pair again.".into()),
                        busy: false,
                    };
                    cx.notify();
                }
                Some(Err(error)) => {
                    this.connection = Connection::Failed(error.to_string().into());
                    cx.notify();
                }
                None => {}
            });
        }));
    }

    pub fn retry(&mut self, cx: &mut Context<Self>) {
        match credentials::load() {
            Some(saved) => self.connect(saved, cx),
            None => {
                self.connection = Connection::Pairing {
                    error: None,
                    busy: false,
                };
                cx.notify();
            }
        }
    }

    /// Forgets the credential and returns to pairing.
    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        credentials::clear();
        self.disconnect(cx);
        self.connection = Connection::Pairing {
            error: None,
            busy: false,
        };
        cx.notify();
    }

    /// Drops everything tied to the connection: streams, the client, the open thread (its client
    /// clone, stream and timer) and the selection.
    fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.config_stream = None;
        self.shell_stream = None;
        self.connection_tasks.clear();
        self.epoch = watch::channel(()).0;
        self.client = None;
        self.shell = ShellState::default();
        self.shell_version += 1;
        self.providers.clear();
        self.config_version += 1;
        self.responding.clear();
        self.interrupting = None;
        self.reconnect_warning = false;
        self.reconnect_timer = None;
        self.open_visit = None;
        self.last_visit = None;
        self.side_chat = None;
        self.thread.update(cx, ThreadModel::close);
        if self.selection != Selection::None {
            self.selection = Selection::None;
            cx.emit(SelectionChanged);
        }
    }

    fn connected(&mut self, client: Client, cx: &mut Context<Self>) {
        self.connection = Connection::Connected;
        let mut status = client.status();
        self.connection_tasks.push(cx.spawn(async move |this, cx| {
            while status.changed().await.is_ok() {
                let current = *status.borrow_and_update();
                let alive = this
                    .update(cx, |this, cx| this.status_changed(current, cx))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));
        match client.subscribe_server_config() {
            Ok(config) => {
                let (pump, mut batches) = bridge::pump(config);
                self.config_stream = Some(pump);
                self.connection_tasks.push(cx.spawn(async move |this, cx| {
                    while let Some(batch) = batches.recv().await {
                        if this
                            .update(cx, |this, cx| this.apply_config(batch, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                }));
            }
            Err(error) => self.notice = Some(error.to_string().into()),
        }
        self.client = Some(client);
        self.subscribe_shell(cx);
        if let Selection::Thread(id) = self.selection.clone() {
            self.open_thread(id, cx);
        }
        cx.notify();
    }

    fn status_changed(&mut self, status: ConnectionStatus, cx: &mut Context<Self>) {
        self.connection = match status {
            ConnectionStatus::Connected => Connection::Connected,
            ConnectionStatus::Reconnecting => Connection::Reconnecting,
            ConnectionStatus::Closed => Connection::Failed("Disconnected from the server.".into()),
        };
        if status == ConnectionStatus::Reconnecting {
            if self.reconnect_timer.is_none() {
                self.reconnect_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(RECONNECT_WARNING_GRACE)
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        this.reconnect_warning = this.connection == Connection::Reconnecting;
                        cx.notify();
                    });
                }));
            }
        } else {
            self.reconnect_timer = None;
            self.reconnect_warning = false;
        }
        cx.notify();
    }

    /// Whether a send can go out now. The web app refuses to send while the socket is down and
    /// keeps the draft (`useComposerSend`: "Not connected: message not sent").
    pub fn can_send(&self) -> bool {
        self.client.is_some() && self.connection == Connection::Connected
    }

    /// (Re)subscribes to the shell: a fresh snapshot replaces the held rows when it arrives.
    fn subscribe_shell(&mut self, cx: &mut Context<Self>) {
        self.shell_stream = None;
        let Some(client) = &self.client else {
            return;
        };
        match client.subscribe_shell() {
            Ok(shell) => {
                self.shell.resubscribed();
                let (pump, mut batches) = bridge::pump(shell);
                let task = cx.spawn(async move |this, cx| {
                    while let Some(batch) = batches.recv().await {
                        if this
                            .update(cx, |this, cx| this.apply_shell(batch, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                self.shell_stream = Some((pump, task));
            }
            Err(error) => self.notice = Some(error.to_string().into()),
        }
    }

    fn apply_config(
        &mut self,
        batch: Batch<t3_client::t3_protocol::config::ServerConfigStreamEvent>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(event)) => match event.event {
                    ServerConfigEvent::Snapshot { config }
                    | ServerConfigEvent::CompactSnapshot { config } => {
                        self.server_config = serde_json::to_value(&config).unwrap_or_default();
                        if let Some(settings) = &config.settings {
                            self.server_settings = settings.clone();
                        }
                        self.environment_label = Some(config.environment.label.clone());
                        self.environment_id = Some(config.environment.environment_id.clone());
                        self.capabilities = Some(config.environment.capabilities.clone());
                        crate::keybindings::apply(&config.keybindings, cx);
                        self.keybindings = Some(config.keybindings);
                        if let Some(settings) = &config.settings {
                            self.favorites = parse_favorites(settings);
                            self.snooze_presets = settings.get("snoozePresets").cloned();
                            self.add_project_base_directory = settings
                                .get("addProjectBaseDirectory")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                        }
                        self.new_projects_root = config
                            .extra
                            .get("newProjectsRoot")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        self.providers = config.providers;
                        changed = true;
                    }
                    ServerConfigEvent::KeybindingsUpdated { payload } => {
                        if let Some(issues) = payload.get("issues") {
                            self.server_config["issues"] = issues.clone();
                        }
                        if let Some(resolved) = payload["keybindings"].as_array() {
                            crate::keybindings::apply(resolved, cx);
                            self.keybindings = Some(resolved.clone());
                            changed = true;
                        }
                    }
                    ServerConfigEvent::SettingsUpdated { payload } => {
                        if payload["settings"].is_object() {
                            self.server_settings = payload["settings"].clone();
                        }
                        self.favorites = parse_favorites(&payload["settings"]);
                        if let Some(presets) = payload["settings"].get("snoozePresets") {
                            self.snooze_presets = Some(presets.clone());
                        }
                        if let Some(base) = payload["settings"].get("addProjectBaseDirectory") {
                            self.add_project_base_directory = base.as_str().map(str::to_owned);
                        }
                        changed = true;
                    }
                    ServerConfigEvent::ProviderStatuses { payload } => {
                        self.providers = payload.providers;
                        changed = true;
                    }
                    _ => {}
                },
                Ok(StreamEvent::Resubscribed) => {}
                Err(error) => self.notice = Some(error.to_string().into()),
            }
        }
        if changed {
            self.config_version += 1;
            cx.notify();
        }
    }

    fn apply_shell(&mut self, batch: Batch<ShellStreamItem>, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut resync = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(item)) => match self.shell.apply(item) {
                    Ok(applied) => changed |= applied,
                    Err(NeedsResync) => {
                        resync = true;
                        break;
                    }
                },
                Ok(StreamEvent::Resubscribed) => self.shell.resubscribed(),
                Err(CallError::Refused(status)) => {
                    // The server refused the credential on reconnect (401/403) or the protocol
                    // (426): the client gave up for good, so pair again.
                    credentials::clear();
                    self.disconnect(cx);
                    self.connection = Connection::Pairing {
                        error: Some(
                            format!("The server refused this device (HTTP {status}). Pair again.")
                                .into(),
                        ),
                        busy: false,
                    };
                    cx.notify();
                    return;
                }
                // An item we can't read leaves the rows behind the server: start over from a
                // snapshot, like the TS client.
                Err(CallError::Decode(_)) => {
                    resync = true;
                    break;
                }
                Err(error) => self.notice = Some(error.to_string().into()),
            }
        }
        if resync {
            self.subscribe_shell(cx);
        }
        if changed {
            self.shell_version += 1;
            self.load_favicons(cx);
        }
        if changed && self.selection == Selection::None && self.shell.synchronized {
            // Like the web app's root route: open a new thread in the latest project.
            let latest = self
                .shell
                .threads
                .values()
                .filter(|thread| thread.is_listed() && thread.archived_at.is_none())
                .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
                .map(|thread| thread.project_id.clone())
                .or_else(|| {
                    self.shell
                        .projects
                        .first()
                        .map(|project| project.id.clone())
                });
            if let Some(project) = latest {
                self.start_draft(project, cx);
            }
        }
        if changed {
            self.finish_side_chat(cx);
            self.visit_open_thread(cx);
            cx.notify();
        }
    }

    /// Opens a page; the chat comes back on the next thread or draft picked.
    pub fn open_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    pub fn select_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.select_thread(id, cx));
            return;
        }
        // `resolveThreadOpenRoute`: a side chat opens as a tab of its parent.
        let side_chat = self.shell.threads.get(&id).filter(|t| t.is_side_chat());
        if let Some(parent) = side_chat.and_then(|t| t.lineage.parent_thread_id.clone()) {
            self.select_thread(parent.clone(), cx);
            cx.emit(side_chat::OpenSideChat { parent, chat: id });
            return;
        }
        self.open_in_main_view(id, cx);
    }

    /// Opens a thread at one of its messages (`openAssistantCitation`).
    pub fn show_message(&mut self, thread: ThreadId, message: String, cx: &mut Context<Self>) {
        if self.selection != Selection::Thread(thread.clone()) {
            if let Some(host) = &self.host {
                host.update(cx, |host, cx| host.show_message(thread, message, cx));
                return;
            }
            self.open_in_main_view(thread, cx);
        }
        self.thread
            .update(cx, |model, cx| model.show_message(message, cx));
    }

    /// The thread a subagent leads back to, unless its panel is already beside it
    /// (`parentThreadLink`).
    pub fn subagent_parent(&self, thread: &ThreadShell, cx: &App) -> Option<ThreadId> {
        let parent = thread.lineage.parent_thread_id.clone()?;
        let host = self.host.as_ref().map(|host| &host.read(cx).selection);
        (host != Some(&Selection::Thread(parent.clone()))).then_some(parent)
    }

    /// Shows a thread as the main chat, even one that otherwise opens beside its parent.
    pub fn open_in_main_view(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.open_in_main_view(id, cx));
            return;
        }
        self.open_page(Page::Chat, cx);
        if self.selection == Selection::Thread(id.clone()) {
            return;
        }
        self.selection = Selection::Thread(id.clone());
        self.notice = None;
        self.open_visit = Some(id.clone());
        self.open_thread(id, cx);
        self.visit_open_thread(cx);
        cx.emit(SelectionChanged);
        cx.notify();
    }

    /// `thread.visit` for the open thread (`threadVisits.ts`, simplified): once when it is opened,
    /// and again when a run finished since the last visit, which clears its Done badge.
    fn visit_open_thread(&mut self, cx: &mut Context<Self>) {
        let Selection::Thread(id) = &self.selection else {
            return;
        };
        let Some(thread) = self.shell.threads.get(id) else {
            return;
        };
        let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
        let visited_at = thread.updated_at.clone();
        let opened = self.open_visit.as_ref() == Some(id);
        let unseen_completion = match (field("latestRunCompletedAt"), field("lastVisitedAt")) {
            (Some(completed), Some(visited)) => completed > visited,
            (Some(_), None) => true,
            _ => false,
        };
        let already_sent = self
            .last_visit
            .as_ref()
            .is_some_and(|(sent_id, sent_at)| sent_id == id && *sent_at >= visited_at);
        if !opened && (!unseen_completion || already_sent) {
            return;
        }
        let command = Command::ThreadVisit {
            command_id: new_id(),
            thread_id: id.clone(),
            visited_at: visited_at.clone(),
            opened: opened.then_some(true),
            search_query: None,
        };
        self.last_visit = Some((id.clone(), visited_at));
        self.open_visit = None;
        self.dispatch(command, cx, |_, _| {});
    }

    pub fn start_draft(&mut self, project_id: ProjectId, cx: &mut Context<Self>) {
        self.begin_draft(project_id, None, cx);
    }

    /// A draft with something in it stays in the sidebar and a new one opens; an empty one of the
    /// same project and group is used again (`useNewThreadHandler`).
    fn begin_draft(&mut self, project: ProjectId, group: Option<Group>, cx: &mut Context<Self>) {
        let open = self.open_draft_home().filter(|(id, home)| {
            home.project == project
                && home.group.as_ref().map(|group| &group.id) == group.as_ref().map(|g| &g.id)
                && !crate::composer::draft_written(id, cx)
        });
        let (id, created_at) = match open {
            Some((id, home)) => (id, home.created_at),
            None => (new_id(), crate::time::now_ms()),
        };
        let home = DraftHome {
            project,
            group,
            created_at,
        };
        self.open_draft(id, home, cx);
    }

    /// The open draft: its thread to be, and where it starts.
    pub fn open_draft_home(&self) -> Option<(ThreadId, DraftHome)> {
        let Selection::Draft { project, id } = &self.selection else {
            return None;
        };
        let home = DraftHome {
            project: project.clone(),
            group: self.draft_group.clone(),
            created_at: self.draft_created,
        };
        Some((id.clone(), home))
    }

    pub fn open_draft(&mut self, id: ThreadId, home: DraftHome, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.open_draft(id, home, cx));
            return;
        }
        self.page = Page::Chat;
        self.selection = Selection::Draft {
            project: home.project,
            id,
        };
        self.draft_group = home.group;
        self.draft_created = home.created_at;
        self.notice = None;
        self.thread.update(cx, ThreadModel::close);
        cx.emit(SelectionChanged);
        cx.notify();
    }

    pub fn start_draft_in_group(
        &mut self,
        project_id: ProjectId,
        group: Group,
        cx: &mut Context<Self>,
    ) {
        self.begin_draft(project_id, Some(group), cx);
    }

    /// The server's Thread groups setting (Settings → Labs).
    pub fn thread_groups(&self) -> bool {
        self.server_settings["threadGroupsEnabled"] == Value::Bool(true)
    }

    /// A capability the server advertises.
    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.extra.get(capability))
            == Some(&Value::Bool(true))
    }

    /// Moves threads into a group, or out of theirs (`useSetThreadGroups`). A thread that changed
    /// group since keeps its newer one.
    pub fn set_group(
        &mut self,
        threads: Vec<ThreadId>,
        group: Option<Group>,
        cx: &mut Context<Self>,
    ) {
        let target = group.as_ref().map_or(Value::Null, Group::wire);
        for id in threads {
            let Some(thread) = self.shell.threads.get(&id) else {
                continue;
            };
            let expected = crate::thread_list::group(thread);
            if expected == group {
                continue;
            }
            let fields = json!({
                "group": target,
                "expectedGroup": expected.as_ref().map_or(Value::Null, Group::wire),
            });
            self.thread_command("thread.group.set", &id, fields, cx, |_, error, cx| {
                if let Some(error) = error {
                    // One toast however many threads failed.
                    crate::toast::show(
                        crate::toast::Toast::new(
                            crate::toast::Kind::Error,
                            "Some threads could not be updated",
                        )
                        .id("thread-group-failed")
                        .description(error),
                        cx,
                    );
                }
            });
        }
    }

    /// The open thread, or the thread the open draft will become.
    pub fn surface_thread_id(&self) -> Option<ThreadId> {
        match &self.selection {
            Selection::Thread(id) => Some(id.clone()),
            Selection::Draft { id, .. } => Some(id.clone()),
            Selection::None => None,
        }
    }

    /// The project for a new thread: the open thread's, else the first listed.
    pub fn current_project(&self, cx: &App) -> Option<ProjectId> {
        match &self.selection {
            Selection::Draft { project, .. } => Some(project.clone()),
            Selection::Thread(id) => self
                .shell
                .threads
                .get(id)
                .map(|thread| thread.project_id.clone())
                .or_else(|| {
                    self.thread
                        .read(cx)
                        .detail
                        .as_ref()
                        .map(|detail| detail.thread.project_id.clone())
                }),
            Selection::None => None,
        }
        .or_else(|| {
            self.shell
                .projects
                .first()
                .map(|project| project.id.clone())
        })
    }

    fn open_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let root = self.workspace_root_of_thread(&id);
        self.thread
            .update(cx, |thread, cx| thread.open(id, root, client, None, cx));
    }

    fn workspace_root_of_thread(&self, id: &str) -> String {
        self.shell
            .threads
            .get(id)
            .and_then(|thread| self.project_root(&thread.project_id))
            .unwrap_or_default()
    }

    /// The folder the open thread or draft works in: its worktree, else its project's root.
    pub fn workspace_folder(&self) -> Option<String> {
        let (worktree, project) = match &self.selection {
            Selection::Thread(id) => {
                let thread = self.shell.threads.get(id)?;
                (thread.worktree_path.clone(), &thread.project_id)
            }
            Selection::Draft { project, .. } => match &self.draft_workspace {
                WorkspaceStrategy::ExistingWorktree { worktree_path, .. } => {
                    (Some(worktree_path.clone()), project)
                }
                _ => (None, project),
            },
            Selection::None => return None,
        };
        worktree
            .filter(|path| !path.is_empty())
            .or_else(|| self.project_root(project))
            .filter(|path| !path.is_empty())
    }

    pub fn project_root(&self, project_id: &str) -> Option<String> {
        self.shell
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .map(|project| project.workspace_root.clone())
    }

    /// Sends the composer text: a turn on the open thread, or a new thread from a draft. The
    /// composer has already cleared it; a send that fails hands it back ([`DraftRestored`]).
    /// `false` when nothing was sent and the caller should keep the text.
    pub fn send(
        &mut self,
        message: Outgoing,
        model: Option<ModelSelection>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_send() {
            crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Warning,
                    "Not connected: message not sent",
                )
                .description("Reconnecting to the environment. Try again once it is connected."),
                cx,
            );
            return false;
        }
        self.notice = None;
        let selection = self.selection.clone();
        match selection.clone() {
            Selection::Thread(thread_id) => {
                // `useComposerSend`: the model the composer shows, the title seed and the
                // context records the prompt still references ride on every send.
                let (failed, unsent) = (selection.clone(), message.clone());
                let mut dispatch = MessageDispatch::new(thread_id.clone(), message.body());
                dispatch.attachments = message.wire();
                dispatch.model_selection = model.or_else(|| {
                    self.thread
                        .read(cx)
                        .detail
                        .as_ref()
                        .map(|detail| detail.thread.model_selection.clone())
                });
                dispatch.title_seed = Some(crate::chips::title_seed(
                    &message.text,
                    &message.attachments,
                ));
                if let Some(context) = message.context.clone() {
                    dispatch.extra.insert("context".into(), context);
                }
                if message.fresh {
                    dispatch.extra.insert("freshContext".into(), true.into());
                }
                let provider = dispatch.model_selection.as_ref();
                let mode = self
                    .compatible_runtime_mode(provider.map(|model| model.instance_id.as_str()), cx)
                    .1;
                let send = move |this: &mut Self, cx: &mut Context<Self>| {
                    this.dispatch(Command::MessageDispatch(dispatch), cx, move |_, cx| {
                        cx.emit(DraftRestored {
                            selection,
                            message,
                            focus: false,
                        });
                    });
                };
                if self
                    .thread_runtime_mode(cx)
                    .is_none_or(|current| current == mode)
                {
                    send(self, cx);
                    return true;
                }
                // The turn has to start in the picked mode, so the message waits for it.
                let fields = json!({"runtimeMode": mode, "createdAt": crate::time::iso_from_ms(crate::time::now_ms())});
                self.thread_command(
                    "thread.runtime-mode.set",
                    &thread_id,
                    fields,
                    cx,
                    move |this, error, cx| match error {
                        None => send(this, cx),
                        Some(error) => {
                            this.notice = Some(error.into());
                            cx.emit(DraftRestored {
                                selection: failed,
                                message: unsent,
                                focus: false,
                            });
                        }
                    },
                );
                true
            }
            Selection::Draft {
                project: project_id,
                ..
            } => {
                let Some(model) = model else {
                    self.notice = Some("Pick a model first.".into());
                    cx.notify();
                    return false;
                };
                if self.thread.read(cx).busy {
                    return false;
                }
                self.launch(project_id, message, model, cx);
                true
            }
            Selection::None => false,
        }
    }

    fn launch(
        &mut self,
        project_id: ProjectId,
        message: Outgoing,
        model: ModelSelection,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let draft = self.selection.clone();
        let Selection::Draft { id: thread_id, .. } = draft.clone() else {
            return;
        };
        let title = crate::chips::title_seed(&message.text, &message.attachments);
        let mut message_extra = Extra::new();
        if let Some(context) = message.context.clone() {
            message_extra.insert("context".into(), context);
        }
        let launch = ThreadLaunch {
            command_id: new_id(),
            creation_source: Some(CreationSource::Web),
            thread_id: Some(thread_id.clone()),
            project_id,
            title,
            generate_title: Some(true),
            model_selection: model.clone(),
            runtime_mode: self.compatible_runtime_mode(Some(&model.instance_id), cx).1,
            interaction_mode: InteractionMode::Default,
            workspace_strategy: self.draft_workspace.clone(),
            initial_message: Some(InitialMessage {
                message_id: Some(new_id()),
                text: message.body(),
                attachments: message.wire(),
                extra: message_extra,
            }),
            extra: self
                .draft_group
                .as_ref()
                .filter(|_| self.thread_groups())
                .map(|group| ("group".to_owned(), group.wire()))
                .into_iter()
                .collect(),
        };
        self.thread
            .update(cx, |thread, cx| thread.set_busy(true, cx));
        let epoch = self.epoch.subscribe();
        let request = bridge::spawn(resend_after_socket_loss(client, epoch, move |client| {
            let launch = launch.clone();
            async move { client.launch_thread(&launch).await }
        }));
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.thread
                    .update(cx, |thread, cx| thread.set_busy(false, cx));
                match result {
                    // Open the new thread only if the user is still on the draft that made it.
                    Some(Ok(launched)) if this.selection == draft => {
                        this.picked_modes.remove(&draft);
                        this.selection = Selection::Thread(launched.thread_id.clone());
                        let seed = ThreadSnapshot {
                            snapshot_sequence: launched.sequence.unwrap_or_default(),
                            projection: *launched.projection,
                            extra: Extra::new(),
                        };
                        let client = this.client.clone();
                        let root = this
                            .project_root(&seed.projection.thread.project_id)
                            .unwrap_or_default();
                        this.open_visit = Some(launched.thread_id.clone());
                        this.thread.update(cx, |thread, cx| {
                            thread.open(launched.thread_id, root, client, Some(seed), cx);
                        });
                        this.visit_open_thread(cx);
                        cx.emit(SelectionChanged);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        this.notice = Some(error.to_string().into());
                        cx.emit(DraftRestored {
                            selection: draft,
                            message,
                            focus: false,
                        });
                    }
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether Stop was pressed for the open thread's live run and hasn't landed yet.
    pub fn is_interrupting(&self, cx: &App) -> bool {
        let Some((run_id, _)) = &self.interrupting else {
            return false;
        };
        self.thread
            .read(cx)
            .detail
            .as_ref()
            .and_then(ThreadDetail::activity_run)
            .is_some_and(|run| &run.id == run_id)
    }

    /// Stops the live run: the newest preparing, starting, running or waiting one
    /// (`interruptThreadTurn`), never a queued follow-up.
    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        if self.is_interrupting(cx) {
            return;
        }
        let Some((thread_id, run_id)) = self.thread.read(cx).detail.as_ref().and_then(|detail| {
            let run = detail.activity_run()?;
            Some((detail.thread.id.clone(), run.id.clone()))
        }) else {
            return;
        };
        let timeout = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(STOP_PENDING_MAX).await;
            let _ = this.update(cx, |this, cx| {
                this.interrupting = None;
                cx.notify();
            });
        });
        self.interrupting = Some((run_id.clone(), timeout));
        let command = Command::RunInterrupt {
            command_id: new_id(),
            thread_id,
            run_id,
            reason: None,
            hold_queue: Some(true),
        };
        self.dispatch(command, cx, |this, _| this.interrupting = None);
        cx.notify();
    }

    pub fn respond_approval(
        &mut self,
        request_id: String,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.open_thread_id(cx) else {
            return;
        };
        if !self.responding.insert(request_id.clone()) {
            return;
        }
        let respond = RuntimeRequestRespond::approval(thread_id, request_id.clone(), decision);
        self.dispatch(
            Command::RuntimeRequestRespond(respond),
            cx,
            move |this, _| {
                this.responding.remove(&request_id);
            },
        );
        cx.notify();
    }

    pub fn answer(
        &mut self,
        request_id: String,
        answers: Map<String, Value>,
        attachments: Map<String, Value>,
        cx: &mut Context<Self>,
    ) {
        let Some(thread_id) = self.open_thread_id(cx) else {
            return;
        };
        if !self.responding.insert(request_id.clone()) {
            return;
        }
        let mut respond = RuntimeRequestRespond::answers(thread_id, request_id.clone(), answers);
        if !attachments.is_empty() {
            respond
                .extra
                .insert("attachmentsByQuestionId".into(), attachments.into());
        }
        self.dispatch(
            Command::RuntimeRequestRespond(respond),
            cx,
            move |this, _| {
                this.responding.remove(&request_id);
            },
        );
        cx.notify();
    }

    /// `thread.user-input.dismiss`: puts a question away without an answer.
    pub fn dismiss_question(&mut self, request_id: String, cx: &mut Context<Self>) {
        let Some(thread_id) = self.open_thread_id(cx) else {
            return;
        };
        if !self.responding.insert(request_id.clone()) {
            return;
        }
        let command = Command::ThreadUserInputDismiss {
            command_id: new_id(),
            thread_id,
            request_id: request_id.clone(),
        };
        self.dispatch(command, cx, move |this, _| {
            this.responding.remove(&request_id);
        });
        cx.notify();
    }

    fn open_thread_id(&self, cx: &App) -> Option<ThreadId> {
        self.thread.read(cx).thread_id.clone()
    }

    /// Dispatches `command`, re-sending it after a socket loss; `on_failure` runs (and the error
    /// shows) if it still fails.
    fn dispatch(
        &mut self,
        command: Command,
        cx: &mut Context<Self>,
        on_failure: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.client.clone() else {
            on_failure(self, cx);
            return;
        };
        let epoch = self.epoch.subscribe();
        let request = bridge::spawn(resend_after_socket_loss(client, epoch, move |client| {
            let command = command.clone();
            async move { client.dispatch(&command).await }
        }));
        cx.spawn(async move |this, cx| {
            if let Some(Err(error)) = request.await {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(error.to_string().into());
                    on_failure(this, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// A command the user can take back from the sidebar footer (`showThreadUndoNotice`).
    fn thread_action(
        &mut self,
        kind: &'static str,
        thread_id: ThreadId,
        fields: Value,
        failure: &'static str,
        undo: Option<UndoAction>,
        cx: &mut Context<Self>,
    ) {
        self.thread_command(kind, &thread_id, fields, cx, move |this, error, cx| {
            if let Some(error) = error {
                crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, failure).description(error),
                    cx,
                );
                return;
            }
            if let Some(action) = undo {
                this.show_undo(action, cx);
            }
        });
    }

    fn show_undo(&mut self, action: UndoAction, cx: &mut Context<Self>) {
        // Same action in a row groups ("Settled 2,"); another action starts over.
        let mut actions = match self.undo.take() {
            Some(notice)
                if notice.actions.first().map(UndoAction::label) == Some(action.label()) =>
            {
                notice.actions
            }
            _ => Vec::new(),
        };
        actions.push(action);
        let expiry = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(UNDO_FOR).await;
            let _ = this.update(cx, |this, cx| {
                this.undo = None;
                cx.notify();
            });
        });
        self.undo = Some(UndoNotice {
            actions,
            _expiry: expiry,
        });
        self.undo_claims_shortcut = true;
        cx.notify();
    }

    /// `discardComposerDraft`, from the thread's sidebar row.
    pub fn discard_draft(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if let Some((id, home)) = self.open_draft_home()
            && id == thread_id
        {
            // The composer puts the draft away before it can be discarded.
            self.open_draft(
                new_id(),
                DraftHome {
                    group: None,
                    created_at: crate::time::now_ms(),
                    ..home
                },
                cx,
            );
            let session = cx.entity();
            cx.defer(move |cx| session.update(cx, |this, cx| this.discard_draft(thread_id, cx)));
            return;
        }
        if let Some(draft) = crate::composer::SavedDrafts::discard(&thread_id, cx) {
            let draft = Box::new(draft);
            self.show_undo(UndoAction::Discarded { thread_id, draft }, cx);
        }
    }

    /// `undoLatestThreadAction`.
    pub fn undo_thread_action(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(notice) = self.undo.take() else {
            return false;
        };
        for action in notice.actions {
            let (kind, thread_id, fields, failure) = match action {
                UndoAction::Settled {
                    thread_id,
                    unsettled_at,
                } => (
                    "thread.unsettle",
                    thread_id,
                    json!({"reason": "user", "restoreUnsettledAt": unsettled_at}),
                    "Failed to undo settle",
                ),
                UndoAction::Snoozed { thread_id } => (
                    "thread.unsnooze",
                    thread_id,
                    json!({"reason": "user"}),
                    "Failed to wake thread",
                ),
                UndoAction::Archived { thread_id } => (
                    "thread.unarchive",
                    thread_id,
                    json!({}),
                    "Failed to undo archive",
                ),
                UndoAction::Unpinned { thread_id, key } => {
                    self.pin_at(thread_id, key, "Failed to undo unpin", cx);
                    continue;
                }
                UndoAction::Discarded { thread_id, draft } => {
                    if !crate::composer::SavedDrafts::restore(&thread_id, *draft, cx) {
                        crate::toast::show(
                            crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                "Failed to restore draft",
                            )
                            .description("The draft has new content."),
                            cx,
                        );
                    }
                    continue;
                }
            };
            self.thread_action(kind, thread_id, fields, failure, None, cx);
        }
        cx.notify();
        true
    }

    /// Moves off the open thread when it is among those leaving the list
    /// (`planForwardNavigation`).
    fn leave_if_open(&mut self, leaving: &[ThreadId], cx: &mut Context<Self>) {
        let Selection::Thread(thread_id) = &self.selection else {
            return;
        };
        if !leaving.contains(thread_id) {
            return;
        }
        let grouped = self.thread_groups();
        let shelves =
            crate::thread_list::Shelves::of(&self.shell, "", crate::time::now_ms(), grouped);
        let toggled = grouped.then(|| crate::thread_groups::toggled(cx));
        let hidden = |id: &ThreadId| {
            toggled.as_ref().is_some_and(|toggled| {
                self.shell
                    .threads
                    .get(id)
                    .and_then(crate::thread_list::group)
                    .is_some_and(|group| toggled.contains(&group.id))
            })
        };
        match shelves.neighbour(thread_id, leaving, hidden) {
            Some(next) => self.select_thread(next, cx),
            None => {
                if let Some(project) = self
                    .shell
                    .threads
                    .get(thread_id)
                    .map(|t| t.project_id.clone())
                {
                    self.start_draft(project, cx);
                }
            }
        }
    }

    pub fn settle_all(&mut self, threads: Vec<ThreadId>, cx: &mut Context<Self>) {
        self.leave_if_open(&threads, cx);
        for id in threads {
            self.settle(id, cx);
        }
    }

    pub fn settle(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let Some(thread) = self.shell.threads.get(&thread_id) else {
            return;
        };
        if crate::thread_list::is_settled(thread) {
            return;
        }
        let unsettled_at = thread
            .extra
            .get("unsettledAt")
            .cloned()
            .unwrap_or(Value::Null);
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        let undo = UndoAction::Settled {
            thread_id: thread_id.clone(),
            unsettled_at,
        };
        self.thread_action(
            "thread.settle",
            thread_id,
            json!({}),
            "Failed to settle thread",
            Some(undo),
            cx,
        );
    }

    pub fn unsettle(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_action(
            "thread.unsettle",
            thread_id,
            json!({"reason": "user"}),
            "Failed to un-settle thread",
            None,
            cx,
        );
    }

    pub fn snooze_all(&mut self, threads: Vec<ThreadId>, until: &str, cx: &mut Context<Self>) {
        self.leave_if_open(&threads, cx);
        for id in threads {
            self.snooze(id, until.to_owned(), cx);
        }
    }

    pub fn snooze(&mut self, thread_id: ThreadId, until: String, cx: &mut Context<Self>) {
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        let undo = UndoAction::Snoozed {
            thread_id: thread_id.clone(),
        };
        self.thread_action(
            "thread.snooze",
            thread_id,
            json!({"snoozedUntil": until}),
            "Failed to snooze thread",
            Some(undo),
            cx,
        );
    }

    pub fn unsnooze(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.thread_action(
            "thread.unsnooze",
            thread_id,
            json!({"reason": "user"}),
            "Failed to wake thread",
            None,
            cx,
        );
    }

    pub fn archive(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        let undo = UndoAction::Archived {
            thread_id: thread_id.clone(),
        };
        self.thread_action(
            "thread.archive",
            thread_id,
            json!({}),
            "Failed to archive thread",
            Some(undo),
            cx,
        );
    }

    pub fn delete(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        self.leave_if_open(std::slice::from_ref(&thread_id), cx);
        self.thread_action(
            "thread.delete",
            thread_id,
            json!({}),
            "Failed to delete thread",
            None,
            cx,
        );
    }

    /// "New thread on {branch}": a draft in the thread's project on its branch, in its worktree
    /// when it has one.
    pub fn start_draft_on_branch(&mut self, thread_id: &ThreadId, cx: &mut Context<Self>) {
        let Some(thread) = self.shell.threads.get(thread_id) else {
            return;
        };
        let project = thread.project_id.clone();
        self.draft_seed = thread.branch.clone().map(|branch| {
            (
                thread
                    .worktree_path
                    .clone()
                    .filter(|path| !path.trim().is_empty()),
                branch,
            )
        });
        self.start_draft(project, cx);
    }

    /// The header's Stop sharing (`closeGuestShare`).
    pub fn stop_guest_share(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let failure = "Failed to stop guest share";
        self.thread_action(
            "thread.guest-share.close",
            thread_id,
            json!({}),
            failure,
            None,
            cx,
        );
    }

    /// Sends a guest's waiting message as a turn, or dismisses it. The server supplies the text.
    pub fn resolve_guest_message(
        &mut self,
        thread_id: ThreadId,
        message_id: &str,
        send: bool,
        cx: &mut Context<Self>,
    ) {
        let failure = "Failed to resolve guest message";
        let (kind, fields) = if send {
            (
                "message.dispatch",
                json!({
                    "messageId": new_id(),
                    "guestMessageId": message_id,
                    "text": "",
                    "attachments": [],
                    "dispatchMode": {"type": "queue_after_active"},
                    "createdBy": "user",
                    "creationSource": "web",
                }),
            )
        } else {
            (
                "thread.guest-message.dismiss",
                json!({"guestMessageId": message_id}),
            )
        };
        self.thread_action(kind, thread_id, fields, failure, None, cx);
    }

    pub fn pin(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let pinned = self
            .shell
            .threads
            .values()
            .filter(|thread| crate::thread_list::is_pinned(thread));
        let key = crate::thread_order::top_pin_key(pinned);
        self.pin_at(thread_id, key, "Failed to pin thread", cx);
    }

    fn pin_at(
        &mut self,
        thread_id: ThreadId,
        key: Option<String>,
        failure: &'static str,
        cx: &mut Context<Self>,
    ) {
        let fields = key.map_or_else(|| json!({}), |key| json!({ "orderKey": key }));
        self.thread_action("thread.pin", thread_id, fields, failure, None, cx);
    }

    pub fn unpin(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let undo = UndoAction::Unpinned {
            key: self
                .shell
                .threads
                .get(&thread_id)
                .and_then(|thread| thread.extra.get("pinOrderKey")?.as_str())
                .map(str::to_owned),
            thread_id: thread_id.clone(),
        };
        self.thread_action(
            "thread.unpin",
            thread_id,
            json!({}),
            "Failed to unpin thread",
            Some(undo),
            cx,
        );
    }

    /// The palette's "Restart agent session": detach every provider session
    /// (`stopThreadSession`, which reads them from `orchestration.getThreadProjection`), then
    /// say so and re-probe the provider with `fresh` so skills, plugins and MCP reload.
    pub fn restart_agent_session(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let Some(thread) = self.shell.threads.get(&thread_id) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        let has_runtime = thread.latest_run_id.is_some();
        let instance_id = thread.provider_instance_id.clone();
        let cwd = thread
            .worktree_path
            .clone()
            .or_else(|| self.project_root(thread.project_id.as_ref()));
        let epoch = self.epoch.subscribe();
        let id = thread_id.clone();
        let request = bridge::spawn(async move {
            if has_runtime {
                let projection: Value = client
                    .call(
                        "orchestration.getThreadProjection",
                        json!({ "threadId": id, "acceptPrunedOffWindowMessages": true,
                                "fields": ["providerSessions"] }),
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                let command_id = new_id();
                let sessions = projection["projection"]["providerSessions"]
                    .as_array()
                    .or_else(|| projection["providerSessions"].as_array())
                    .cloned()
                    .unwrap_or_default();
                for session in sessions {
                    let session_id = session["id"].as_str().unwrap_or_default().to_owned();
                    let payload = json!({
                        "type": "provider-session.detach",
                        "commandId": format!("{command_id}:detach:{session_id}"),
                        "threadId": id,
                        "providerSessionId": session_id,
                        "reason": "client-requested",
                    });
                    resend_after_socket_loss(client.clone(), epoch.clone(), move |client| {
                        let payload = payload.clone();
                        async move {
                            client
                                .call::<Value>(
                                    t3_client::t3_protocol::methods::DISPATCH_COMMAND,
                                    payload,
                                )
                                .await
                        }
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                }
            }
            Ok::<_, String>(client)
        });
        cx.spawn(async move |this, cx| {
            let outcome = request
                .await
                .unwrap_or(Err("The request was cancelled.".into()));
            let _ = this.update(cx, |this, cx| match outcome {
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, "Unable to run command")
                        .description(error),
                    cx,
                ),
                Ok(_) => {
                    crate::toast::show(
                        crate::toast::Toast::new(
                            crate::toast::Kind::Success,
                            "Agent session will restart",
                        )
                        .description(
                            "Your next message restarts the agent. This conversation is kept.",
                        ),
                        cx,
                    );
                    let Some(cwd) = cwd else {
                        return;
                    };
                    this.rpc(
                        "server.refreshProviders",
                        json!({ "instanceId": instance_id, "cwd": cwd, "fresh": true }),
                        cx,
                        |_, result, cx| {
                            if let Err(error) = result {
                                crate::toast::show(
                                    crate::toast::Toast::new(
                                        crate::toast::Kind::Error,
                                        "Unable to run command",
                                    )
                                    .description(error),
                                    cx,
                                );
                            }
                        },
                    );
                }
            });
        })
        .detach();
    }

    /// A thread command the typed protocol doesn't carry (`thread.settle`, `thread.snooze`, …),
    /// dispatched as the web's JSON payload. `on_done` gets the failure message, if any.
    pub fn thread_command(
        &mut self,
        kind: &str,
        thread_id: &ThreadId,
        fields: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<String>, &mut Context<Self>) + 'static,
    ) {
        let mut payload = json!({
            "type": kind,
            "commandId": new_id(),
            "threadId": thread_id,
        });
        if let (Some(payload), Value::Object(fields)) = (payload.as_object_mut(), fields) {
            payload.extend(fields);
        }
        self.command(payload, cx, on_done);
    }

    fn command(
        &mut self,
        payload: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<String>, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.client.clone() else {
            on_done(self, Some("Not connected.".into()), cx);
            return;
        };
        let epoch = self.epoch.subscribe();
        let request = bridge::spawn(resend_after_socket_loss(client, epoch, move |client| {
            let payload = payload.clone();
            async move {
                client
                    .call::<Value>(t3_client::t3_protocol::methods::DISPATCH_COMMAND, payload)
                    .await
            }
        }));
        cx.spawn(async move |this, cx| {
            let error = match request.await {
                Some(Err(error)) => Some(error.to_string()),
                _ => None,
            };
            let _ = this.update(cx, |this, cx| {
                on_done(this, error, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn show_workflow_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.update(cx, |host, cx| host.show_workflow_run(run_id, cx));
            return;
        }
        cx.emit(OpenWorkflowRun(run_id));
        self.open_page(Page::Workflows, cx);
    }

    /// `onForkFromRun`: a new thread that starts from what `run` ended with, opened once made.
    pub fn fork_from_run(&mut self, source: ThreadId, run: RunId, cx: &mut Context<Self>) {
        let title = self
            .shell
            .threads
            .get(&source)
            .map(|thread| format!("{} fork", thread.title));
        let mut fields = json!({"sourcePoint": {"type": "run", "runId": run}});
        if let Some(title) = title {
            fields["title"] = title.into();
        }
        self.fork_to(source, fields, cx, |this, fork, cx| match fork {
            Ok(fork) => this.select_thread(fork, cx),
            Err(error) => crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Error,
                    "Failed to fork this response.",
                )
                .description(error),
                cx,
            ),
        });
    }

    /// `thread.fork`; `on_done` gets the new thread's id, or why there is none.
    fn fork_to(
        &mut self,
        source: ThreadId,
        fields: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<ThreadId, String>, &mut Context<Self>) + 'static,
    ) {
        let target: ThreadId = new_id();
        let mut payload = json!({
            "type": "thread.fork",
            "commandId": new_id(),
            "createdBy": "user",
            "creationSource": "web",
            "sourceThreadId": source,
            "targetThreadId": target,
        });
        if let (Some(payload), Value::Object(fields)) = (payload.as_object_mut(), fields) {
            payload.extend(fields);
        }
        self.command(payload, cx, move |this, error, cx| {
            on_done(this, error.map_or(Ok(target), Err), cx);
        });
    }

    /// Whether this is a second session on another's connection ([`Self::hosted`]).
    pub fn is_hosted(&self) -> bool {
        self.host.is_some()
    }

    fn send_request(
        &self,
        method: &'static str,
        payload: Value,
    ) -> impl Future<Output = Result<Value, String>> + use<> {
        let request = self.client.clone().map(|client| {
            bridge::spawn(async move { client.call::<Value>(method, payload).await })
        });
        async move {
            match request.ok_or("Not connected.")?.await {
                Some(Ok(value)) => Ok(value),
                Some(Err(error)) => Err(error.to_string()),
                None => Err("The request was cancelled.".into()),
            }
        }
    }

    /// A unary call whose answer comes back on the session.
    pub fn rpc(
        &mut self,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        let answer = self.send_request(method, payload);
        cx.spawn(async move |this, cx| {
            let result = answer.await;
            let _ = this.update(cx, |this, cx| {
                on_done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// `useOpenInPreferredEditor`: opens a host path (with an optional `:line:col`) in the
    /// editor last used here, else the first available one in `EDITORS` order.
    pub fn open_in_editor(&mut self, target: String, cx: &mut Context<Self>) {
        let (_, editor) = self.editors(cx);
        let Some(editor) = editor else {
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Error, "Unable to open path")
                    .description("No available editors found."),
                cx,
            );
            return;
        };
        crate::settings::store::set_client(vec![("lastEditor".into(), Value::from(editor))], cx);
        self.rpc(
            "shell.openInEditor",
            serde_json::json!({"cwd": target, "editor": editor}),
            cx,
            |_, result, cx| {
                if let Err(error) = result {
                    crate::toast::show(
                        crate::toast::Toast::new(crate::toast::Kind::Error, "Unable to open path")
                            .description(error),
                        cx,
                    );
                }
            },
        );
    }

    /// The first item of a stream (a subscription's snapshot), then unsubscribes.
    pub fn stream_first(
        &mut self,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.client.clone() else {
            on_done(self, Err("Not connected.".into()), cx);
            return;
        };
        let request = bridge::spawn(async move {
            let mut stream = client
                .stream::<Value>(method, payload)
                .map_err(|error| error.to_string())?;
            loop {
                match stream.next().await {
                    Some(Ok(StreamEvent::Item(value))) => return Ok(value),
                    Some(Ok(StreamEvent::Resubscribed)) => {}
                    Some(Err(error)) => return Err(error.to_string()),
                    None => return Err("The stream ended.".to_owned()),
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = request
                .await
                .unwrap_or_else(|| Err("The request was cancelled.".into()));
            let _ = this.update(cx, |this, cx| {
                on_done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a project the way the palette's project rows do: its latest thread that isn't
    /// settled, else a new draft in it.
    pub fn open_project(&mut self, project: ProjectId, cx: &mut Context<Self>) {
        let latest = self
            .shell
            .threads
            .values()
            .filter(|thread| {
                thread.project_id == project
                    && crate::palette::searchable(thread)
                    && thread.settled_override.as_deref() != Some("settled")
            })
            .max_by_key(|thread| crate::palette::recent_use(thread))
            .map(|thread| thread.id.clone());
        match latest {
            Some(thread) => self.select_thread(thread, cx),
            None => self.start_draft(project, cx),
        }
    }

    /// `addProjectForEnvironment`: a folder that is already a project opens it; else
    /// `project.create` (making the folder when it is missing) and a new thread in it.
    pub fn add_project(&mut self, path: String, cx: &mut Context<Self>) {
        let existing = self
            .shell
            .projects
            .iter()
            .find(|project| project.workspace_root.trim_end_matches('/') == path)
            .map(|project| project.id.clone());
        if let Some(project) = existing {
            self.open_project(project, cx);
            return;
        }
        let project_id = new_id();
        let payload = json!({
            "type": "project.create",
            "commandId": new_id(),
            "projectId": project_id,
            "title": crate::add_project::title_from_path(&path),
            "workspaceRoot": path,
            "createWorkspaceRootIfMissing": true,
            "defaultModelSelection": null,
        });
        self.rpc(
            "projects.mutate",
            payload,
            cx,
            move |this, result, cx| match result {
                Ok(_) => this.start_draft(ProjectId::from(project_id), cx),
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, "Failed to add project")
                        .description(error),
                    cx,
                ),
            },
        );
    }

    /// Reads the live state of each listed thread's first linked issue once (`issues.detail`).
    pub fn fetch_issue_states(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client().cloned() else {
            return;
        };
        let wanted: Vec<Value> = self
            .shell
            .threads
            .values()
            .filter_map(|thread| linked_issues(thread).first().cloned())
            .filter(|link| !self.issue_states.contains_key(&issue_key(link)))
            .collect();
        for link in wanted {
            let key = issue_key(&link);
            self.issue_states.insert(key.clone(), None);
            let client = client.clone();
            let input = serde_json::json!({
                "projectId": link["projectId"],
                "tracker": link["tracker"],
                "host": link["host"],
                "scope": link["scope"],
                "key": link["key"],
            });
            let request =
                bridge::spawn(async move { client.call::<Value>("issues.detail", input).await });
            cx.spawn(async move |this, cx| {
                if let Some(Ok(detail)) = request.await {
                    let _ = this.update(cx, |this, cx| {
                        this.issue_states.insert(key, Some(detail["state"].clone()));
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    /// `ThreadLinkedIssueBadgeControl`: the glyph, its ink and the key, or the count of several.
    pub fn issue_badge(
        &self,
        thread: &ThreadShell,
        theme: &crate::theme::Theme,
    ) -> Option<(&'static str, gpui_kit::Hsla, String)> {
        let issues = linked_issues(thread);
        let first = issues.first()?;
        let state = self.issue_states.get(&issue_key(first)).cloned().flatten();
        let (glyph, tone) = match &state {
            Some(state) => crate::issues::state_glyph(state, theme),
            None => ("circle-dot", theme.muted_foreground),
        };
        let text = if issues.len() == 1 {
            let key = first["displayKey"].as_str().unwrap_or_default().trim();
            key.trim_start_matches('#').to_owned()
        } else {
            format!("+{}", issues.len())
        };
        Some((glyph, tone, text))
    }

    /// Records a pull request answer (`{url, state, isDraft}`); repaints only on a change.
    pub fn observe_pr(&mut self, pr: &Value, cx: &mut Context<Self>) {
        let (Some(url), Some(state)) = (pr["url"].as_str(), pr["state"].as_str()) else {
            return;
        };
        let observation = PrObservation {
            state: state.to_owned(),
            is_draft: pr["isDraft"].as_bool(),
        };
        if self.observed_prs.get(url) != Some(&observation) {
            self.observed_prs.insert(url.to_owned(), observation);
            cx.notify();
        }
    }

    /// `config.scratchWorkspaceRoot`: absent while threads without a project are off.
    pub fn scratch_root(&self) -> Option<&str> {
        self.server_config["scratchWorkspaceRoot"].as_str()
    }

    /// `projectFaviconUrlAtom`: a signed `project-favicon` URL per project, then its bytes. A
    /// URL ending in `project-favicon-missing` means the project has none (the monogram stays).
    fn load_favicons(&mut self, cx: &mut Context<Self>) {
        let Some((base, token)) = self.media.clone() else {
            return;
        };
        let wanted: Vec<(String, Value)> = self
            .shell
            .projects
            .iter()
            .filter(|project| !self.is_scratch_project(project))
            .map(|project| (crate::project_icon::favicon_key(project), project))
            .filter(|(key, _)| {
                !crate::project_icon::favicon_known(key) && !self.favicon_loading.contains(key)
            })
            .map(|(key, project)| {
                let mut resource =
                    json!({"_tag": "project-favicon", "cwd": project.workspace_root});
                if let Some(path) = project.extra.get("faviconPath").and_then(Value::as_str) {
                    resource["path"] = json!(path);
                }
                (key, json!({ "resource": resource }))
            })
            .collect();
        for (key, payload) in wanted {
            self.favicon_loading.insert(key.clone());
            let (base, token) = (base.clone(), token.clone());
            self.rpc("assets.createUrl", payload, cx, move |this, result, cx| {
                let url = result
                    .ok()
                    .and_then(|value| value["relativeUrl"].as_str().map(str::to_owned));
                let Some(url) = url.filter(|url| {
                    let path = url.split(['?', '#']).next().unwrap_or_default();
                    !path.ends_with("/project-favicon-missing")
                }) else {
                    this.favicon_loading.remove(&key);
                    crate::project_icon::set_favicon(key, None);
                    return;
                };
                let Ok(url) = base.join(&url) else {
                    this.favicon_loading.remove(&key);
                    return;
                };
                let fetch = bridge::spawn(async move {
                    let response = reqwest::Client::new()
                        .get(url)
                        .bearer_auth(token)
                        .send()
                        .await
                        .ok()?;
                    if !response.status().is_success() {
                        return None;
                    }
                    let bytes = response.bytes().await.ok()?.to_vec();
                    let format = favicon_format(&bytes)?;
                    let aspect = favicon_aspect(&bytes).unwrap_or(1.);
                    Some(crate::project_icon::Favicon {
                        image: std::sync::Arc::new(gpui_kit::Image::from_bytes(format, bytes)),
                        aspect,
                    })
                });
                cx.spawn(async move |this, cx| {
                    let image = fetch.await.flatten();
                    let _ = this.update(cx, |this, cx| {
                        this.favicon_loading.remove(&key);
                        crate::project_icon::set_favicon(key, image);
                        this.shell_version += 1;
                        cx.notify();
                    });
                })
                .detach();
            });
        }
    }

    /// `isScratchProject`: the "No project" project lives at the scratch workspace root.
    pub fn is_scratch_project(
        &self,
        project: &t3_client::t3_protocol::shell::ProjectShell,
    ) -> bool {
        self.scratch_root().is_some_and(|root| {
            project.workspace_root.trim_end_matches('/') == root.trim_end_matches('/')
        })
    }

    /// The projects "New thread in..." offers: every project but "No project".
    pub fn pickable_projects(
        &self,
    ) -> impl Iterator<Item = &t3_client::t3_protocol::shell::ProjectShell> {
        self.shell
            .projects
            .iter()
            .filter(|project| !self.is_scratch_project(project))
    }

    /// `useScratchProject`: `projects.ensureScratch` finds or creates the "No project" project,
    /// then the draft moves to it.
    pub fn start_scratch(&mut self, cx: &mut Context<Self>) {
        self.rpc(
            "projects.ensureScratch",
            json!({}),
            cx,
            |this, result, cx| match result {
                Ok(value) => {
                    if let Some(project) = value["projectId"].as_str() {
                        this.start_draft(ProjectId::from(project.to_owned()), cx);
                    }
                }
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(
                        crate::toast::Kind::Error,
                        "Could not start without a project",
                    )
                    .description(error),
                    cx,
                ),
            },
        );
    }

    /// `useNewProject`: `projects.createNew` makes the folder, its repository and first
    /// commit; then a new thread opens in it.
    pub fn create_new_project(
        &mut self,
        name: String,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    ) {
        let payload = json!({ "name": name });
        self.rpc(
            "projects.createNew",
            payload,
            cx,
            move |this, result, cx| {
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        crate::toast::show(
                            crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                "Could not create the project",
                            )
                            .description(error),
                            cx,
                        );
                        on_done(this, false, cx);
                        return;
                    }
                };
                let root = value["workspaceRoot"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let toast = match value["commitError"].as_str() {
                    None => crate::toast::Toast::new(
                        crate::toast::Kind::Success,
                        format!("Created {name}"),
                    )
                    .description(root),
                    Some(error) => crate::toast::Toast::new(
                        crate::toast::Kind::Warning,
                        format!("Created {name} without a first commit"),
                    )
                    .description(format!("{error} The project is in {root}.")),
                };
                crate::toast::show(toast, cx);
                if let Some(project) = value["projectId"].as_str() {
                    this.start_draft(ProjectId::from(project.to_owned()), cx);
                }
                on_done(this, true, cx);
            },
        );
    }

    pub fn is_favorite(&self, provider: &str, model: &str) -> bool {
        self.favorites
            .iter()
            .any(|(p, m)| p == provider && m == model)
    }

    /// `useToggleEnvironmentModelFavorite`: sends the desired state (not a toggle) so two
    /// clients starring at once don't cancel out. Shown at once; the server's
    /// `settingsUpdated` then confirms it, or a failure puts it back.
    pub fn toggle_favorite(&mut self, provider: &str, model: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let favorite = !self.is_favorite(provider, model);
        let entry = (provider.to_owned(), model.to_owned());
        if favorite {
            self.favorites.push(entry.clone());
        } else {
            self.favorites.retain(|existing| *existing != entry);
        }
        self.config_version += 1;
        cx.notify();
        let input = json!({ "patch": { "setModelFavorites": [
            { "provider": provider, "model": model, "favorite": favorite }
        ] } });
        let request =
            bridge::spawn(
                async move { client.call::<Value>("server.updateSettings", input).await },
            );
        cx.spawn(async move |this, cx| {
            if matches!(request.await, Some(Ok(_))) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if favorite {
                    this.favorites.retain(|existing| *existing != entry);
                } else if !this.favorites.contains(&entry) {
                    this.favorites.push(entry);
                }
                this.config_version += 1;
                cx.notify();
                crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, "Favorites not saved")
                        .description("Could not save model preferences. Try again."),
                    cx,
                );
            });
        })
        .detach();
    }

    /// Providers a turn can use: enabled, installed and with models.
    pub fn usable_providers(&self) -> impl Iterator<Item = &ServerProvider> {
        self.providers.iter().filter(|provider| {
            provider.enabled && provider.installed && !provider.models.is_empty()
        })
    }
}

/// `resendAfterSocketLoss` (`client-runtime/src/operations/commands.ts`): the socket can drop
/// after the server took a command but before it answered, so a command lost with its socket
/// waits for the reconnect and goes again with the same command id, which the server answers
/// from its receipt. Ends early when the session disconnects (`epoch` drops).
async fn resend_after_socket_loss<T, F, Fut>(
    client: Client,
    mut epoch: watch::Receiver<()>,
    attempt: F,
) -> Result<T, CallError>
where
    F: Fn(Client) -> Fut,
    Fut: Future<Output = Result<T, CallError>>,
{
    let mut status = client.status();
    let mut resends = 0;
    loop {
        status.borrow_and_update();
        match attempt(client.clone()).await {
            Err(CallError::Disconnected) if resends < MAX_LOST_TRANSPORT_RESENDS => {
                resends += 1;
                loop {
                    tokio::select! {
                        changed = status.changed() => if changed.is_err() {
                            return Err(CallError::Disconnected);
                        },
                        _ = epoch.changed() => return Err(CallError::Disconnected),
                    }
                    match *status.borrow_and_update() {
                        ConnectionStatus::Connected => break,
                        ConnectionStatus::Closed => return Err(CallError::Disconnected),
                        ConnectionStatus::Reconnecting => {}
                    }
                }
            }
            result => return result,
        }
    }
}

fn pairing_error(error: &http::HttpRequestError) -> String {
    match error {
        // `PrimaryEnvironmentPairingCredentialRejectedError`.
        http::HttpRequestError::Status { status, .. } if matches!(status.as_u16(), 400 | 401) => {
            "Invalid pairing token. Check the token and try again.".into()
        }
        other => format!("Pairing failed: {other}"),
    }
}

/// The open thread: its live detail, the derived timeline rows and the list state.
pub struct ThreadModel {
    pub thread_id: Option<ThreadId>,
    pub detail: Option<ThreadDetail>,
    /// What the list shows, derived from `detail`.
    pub timeline: Timeline,
    /// Expanded folds and work groups, by key.
    pub expanded: HashSet<String>,
    pub workspace_root: String,
    pub list: ListState,
    pub error: Option<SharedString>,
    /// A message to scroll to once the thread is in.
    wanted: Option<String>,
    /// A launch is in flight.
    pub busy: bool,
    client: Option<Client>,
    pump: Option<Pump>,
    task: Option<Task<()>>,
    /// The last applied sequence, for resuming after a socket loss.
    resume: ResumeCursor,
    /// Text deltas that didn't line up with the held text, for this thread.
    delta_mismatches: u8,
    /// Repaints the "Working for" row once a second, only while a run is live.
    ticker: Option<Task<()>>,
    /// The "Working for" row was drawn since its last tick. A thread hidden behind another screen
    /// doesn't draw it, so its ticks repaint nothing.
    pub working_drawn: std::cell::Cell<bool>,
}

impl ThreadModel {
    fn new() -> Self {
        Self {
            thread_id: None,
            detail: None,
            timeline: Timeline::default(),
            expanded: HashSet::new(),
            workspace_root: String::new(),
            list: new_list_state(0),
            error: None,
            wanted: None,
            busy: false,
            client: None,
            pump: None,
            task: None,
            resume: ResumeCursor::default(),
            delta_mismatches: 0,
            ticker: None,
            working_drawn: std::cell::Cell::new(false),
        }
    }

    pub fn rows(&self) -> &[Row] {
        &self.timeline.rows
    }

    fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        self.busy = busy;
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.pump = None;
        self.task = None;
        self.ticker = None;
        self.client = None;
        self.thread_id = None;
        self.detail = None;
        self.timeline = Timeline::default();
        self.expanded.clear();
        self.error = None;
        self.wanted = None;
        self.list = new_list_state(0);
        cx.notify();
    }

    /// Follows `id`, showing `seed` (a launch result) until the stream's snapshot arrives.
    fn open(
        &mut self,
        id: ThreadId,
        workspace_root: String,
        client: Option<Client>,
        seed: Option<ThreadSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if self.thread_id.as_ref() != Some(&id) {
            self.delta_mismatches = 0;
        }
        self.close(cx);
        self.thread_id = Some(id);
        self.workspace_root = workspace_root;
        self.client = client;
        if let Some(seed) = seed {
            self.detail = Some(ThreadDetail::from_snapshot(seed));
            self.rederive(None, true, cx);
        }
        self.subscribe(cx);
        cx.notify();
    }

    /// (Re)subscribes to the open thread. A fresh subscription always starts with a snapshot; the
    /// held rows stay up until it replaces them.
    fn subscribe(&mut self, cx: &mut Context<Self>) {
        self.pump = None;
        self.task = None;
        let (Some(id), Some(client)) = (&self.thread_id, &self.client) else {
            return;
        };
        self.resume = ResumeCursor::default();
        let options = ThreadSubscribeOptions {
            text_deltas: self.delta_mismatches < MAX_DELTA_MISMATCHES,
            resume: Some(self.resume.clone()),
        };
        match client.subscribe_thread_with(id, options) {
            Ok(subscription) => {
                let (pump, mut batches) = bridge::pump(subscription);
                self.pump = Some(pump);
                self.task = Some(cx.spawn(async move |this, cx| {
                    while let Some(batch) = batches.recv().await {
                        if this.update(cx, |this, cx| this.apply(batch, cx)).is_err() {
                            break;
                        }
                    }
                }));
            }
            Err(error) => self.error = Some(error.to_string().into()),
        }
    }

    fn apply(&mut self, batch: Batch<ThreadStreamItem>, cx: &mut Context<Self>) {
        let mut change = ThreadChange::default();
        let mut snapshot = false;
        let mut resync = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(item)) => {
                    snapshot |= matches!(item, ThreadStreamItem::Snapshot(_));
                    match (&mut self.detail, item) {
                        (detail @ None, ThreadStreamItem::Snapshot(item)) => {
                            *detail = Some(ThreadDetail::from_snapshot(*item));
                        }
                        (Some(detail), item) => match detail.apply(item) {
                            Ok(next) => change.merge(next),
                            // Only a text delta can be off the held text.
                            Err(NeedsResync) => {
                                self.delta_mismatches = self.delta_mismatches.saturating_add(1);
                                resync = true;
                                break;
                            }
                        },
                        (None, _) => {}
                    }
                }
                Ok(StreamEvent::Resubscribed) => {}
                // An item we can't read leaves the thread behind the server: start over from a
                // snapshot (`threads.ts` forces one after a decode defect).
                Err(CallError::Decode(_)) => {
                    resync = true;
                    break;
                }
                Err(error) => {
                    self.error = Some(error.to_string().into());
                    change.meta = true;
                }
            }
        }
        if resync {
            self.subscribe(cx);
        } else if let Some(detail) = &self.detail {
            self.resume.set(detail.cursor);
        }
        if snapshot {
            self.rederive(None, true, cx);
        } else if change.meta || change.rows == RowsChange::Reset {
            self.rederive(None, false, cx);
        } else if let RowsChange::Splice { old, .. } = &change.rows {
            self.rederive(Some(old.start), false, cx);
        } else {
            return;
        }
        cx.notify();
    }

    /// Re-derives the rows from detail row `from` on (everything when `None`) and splices only
    /// the ones that changed into the list; `reset` re-measures every row (a new snapshot).
    fn rederive(&mut self, from: Option<usize>, reset: bool, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else {
            return;
        };
        let before = self.timeline.rows.len();
        let splice = self.timeline.update(
            detail,
            &timeline::Context {
                expanded: &self.expanded,
            },
            from,
        );
        if reset || self.list.item_count() != before {
            self.list.reset(self.timeline.rows.len());
        } else if let Some((old, new_len)) = splice {
            self.list.splice(old, new_len);
        }
        self.ensure_ticker(cx);
        if let Some(message) = self.wanted.take() {
            self.show_message(message, cx);
        }
    }

    /// Scrolls to a row, a little under the top (`TIMELINE_MINIMAP_TARGET_OFFSET`).
    pub fn scroll_to_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.list.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: px(0.),
        });
        self.list.scroll_by(px(-24.));
        cx.notify();
    }

    /// Scrolls to a message, opening the fold it is in.
    fn show_message(&mut self, message: String, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else {
            self.wanted = Some(message);
            return;
        };
        let Some(item) = detail.rows.iter().position(|row| match &row.item.body {
            TurnItemBody::UserMessage { message_id, .. }
            | TurnItemBody::AssistantMessage { message_id, .. } => *message_id == message,
            _ => false,
        }) else {
            return;
        };
        let place = |rows: &[Row]| {
            rows.iter()
                .position(|row| matches!(row, Row::User(at) | Row::Assistant(at) if *at == item))
        };
        if place(self.rows()).is_none()
            && let Some(run) = &detail.rows[item].item.base.run_id
        {
            let fold = format!("fold:{run}");
            if !self.expanded.contains(&fold) {
                self.toggle(fold, cx);
            }
        }
        if let Some(row) = place(self.rows()) {
            self.scroll_to_row(row, cx);
        }
    }

    /// Opens or closes a fold or work group.
    pub fn toggle(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
        self.rederive(None, false, cx);
        cx.notify();
    }

    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        let live = self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.activity_run().is_some());
        if !live {
            self.ticker = None;
            return;
        }
        if self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(crate::time::until_next(1_000))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let Some(ix) = this
                            .timeline
                            .rows
                            .iter()
                            .position(|row| matches!(row, Row::Working { .. }))
                        else {
                            // Let `ensure_ticker` start a new one when a run goes live again.
                            this.ticker = None;
                            return false;
                        };
                        if this.working_drawn.take() {
                            this.list.splice(ix..ix + 1, 1);
                            cx.notify();
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }
}

/// The timeline follows the newest row until the user scrolls up.
fn new_list_state(count: usize) -> ListState {
    let state = ListState::new(count, ListAlignment::Top, px(800.));
    state.set_follow_mode(FollowMode::Tail);
    state
}

/// `showThreadUndoNotice`'s 5 s window.
const UNDO_FOR: Duration = Duration::from_secs(5);

pub enum UndoAction {
    Settled {
        thread_id: ThreadId,
        /// The Active anchor the settle cleared, restored by the undo.
        unsettled_at: Value,
    },
    Snoozed {
        thread_id: ThreadId,
    },
    Archived {
        thread_id: ThreadId,
    },
    Unpinned {
        thread_id: ThreadId,
        key: Option<String>,
    },
    Discarded {
        thread_id: ThreadId,
        draft: Box<crate::composer::SavedDraft>,
    },
}

impl UndoAction {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Settled { .. } => "Settled",
            Self::Snoozed { .. } => "Snoozed",
            Self::Archived { .. } => "Archived",
            Self::Unpinned { .. } => "Unpinned",
            Self::Discarded { .. } => "Discarded",
        }
    }
}

pub struct UndoNotice {
    pub actions: Vec<UndoAction>,
    _expiry: Task<()>,
}

impl UndoNotice {
    /// `SHORT_SUMMARY`: "Settled," or "Settled 2,".
    pub fn summary(&self) -> String {
        let label = self.actions.first().map_or("", UndoAction::label);
        match self.actions.len() {
            1 => format!("{label},"),
            count => format!("{label} {count},"),
        }
    }
}

fn parse_favorites(settings: &Value) -> Vec<(String, String)> {
    settings["favorites"]
        .as_array()
        .map(|favorites| {
            favorites
                .iter()
                .filter_map(|favorite| {
                    Some((
                        favorite["provider"].as_str()?.to_owned(),
                        favorite["model"].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Width over height from a PNG, GIF or JPEG header.
fn favicon_aspect(bytes: &[u8]) -> Option<f32> {
    let (width, height) = if bytes.starts_with(b"\x89PNG") && bytes.len() >= 24 {
        let be = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap_or([0; 4]));
        (be(16), be(20))
    } else if bytes.starts_with(b"GIF") && bytes.len() >= 10 {
        let le = |at: usize| u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
        (le(6), le(8))
    } else {
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg)
            .into_dimensions()
            .ok()?
    };
    (width > 0 && height > 0).then(|| width as f32 / height as f32)
}

/// The image format of favicon bytes (`PROJECT_FAVICON_EXTENSIONS` that GPUI can draw).
fn favicon_format(bytes: &[u8]) -> Option<gpui_kit::ImageFormat> {
    use gpui_kit::ImageFormat;
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
    if head.trim_start().starts_with("<svg") || head.trim_start().starts_with("<?xml") {
        return Some(ImageFormat::Svg);
    }
    Some(match image::guess_format(bytes).ok()? {
        image::ImageFormat::Png => ImageFormat::Png,
        image::ImageFormat::Jpeg => ImageFormat::Jpeg,
        image::ImageFormat::Gif => ImageFormat::Gif,
        image::ImageFormat::WebP => ImageFormat::Webp,
        image::ImageFormat::Bmp => ImageFormat::Bmp,
        image::ImageFormat::Ico => ImageFormat::Ico,
        _ => return None,
    })
}

/// [`Session::rpc`] for another entity, which gets the answer outside any update of the session
/// and may read it.
pub fn request<T: 'static>(
    session: &Entity<Session>,
    method: &'static str,
    payload: Value,
    cx: &mut Context<T>,
    on_done: impl FnOnce(&mut T, Result<Value, String>, &mut Context<T>) + 'static,
) {
    let answer = session.read(cx).send_request(method, payload);
    cx.spawn(async move |this, cx| {
        let result = answer.await;
        let _ = this.update(cx, |this, cx| on_done(this, result, cx));
    })
    .detach();
}

fn linked_issues(thread: &ThreadShell) -> &[Value] {
    let issues = thread.extra.get("issues").and_then(Value::as_array);
    issues.map_or(&[], Vec::as_slice)
}

fn issue_key(link: &Value) -> String {
    ["tracker", "host", "scope", "key"]
        .map(|field| link[field].as_str().unwrap_or_default().to_lowercase())
        .join(" ")
}
