//! The app's connection to one T3 server and the state views read: pairing, the socket's
//! health, the provider catalog, the shell (projects and threads) and the open thread.
//!
//! Two entities, so a streamed token repaints only the timeline: [`Session`] (connection,
//! config, shell, selection) and [`ThreadModel`] (the open thread's detail and list state).

use std::collections::HashSet;
use std::time::Duration;

use gpui_kit::{
    App, AppContext, Context, Entity, EventEmitter, FollowMode, ListAlignment, ListState,
    SharedString, Task, px,
};
use serde_json::{Map, Value};
use t3_client::store::{NeedsResync, RowsChange, ShellState, ThreadChange, ThreadDetail};
use t3_client::t3_protocol::commands::{
    Command, InitialMessage, MessageDispatch, RuntimeRequestRespond, ThreadLaunch,
    WorkspaceStrategy,
};
use t3_client::t3_protocol::common::{
    ApprovalDecision, CreationSource, InteractionMode, ModelSelection, ProjectId, RuntimeMode,
    ThreadId, new_id,
};
use t3_client::t3_protocol::config::{ServerConfigEvent, ServerProvider};
use t3_client::t3_protocol::http::parse_pairing_url;
use t3_client::t3_protocol::serde_util::Extra;
use t3_client::t3_protocol::shell::ShellStreamItem;
use t3_client::t3_protocol::thread::{ThreadSnapshot, ThreadStreamItem};
use t3_client::{
    CallError, Client, ConnectError, ConnectOptions, ConnectionStatus, StreamEvent, http,
};
use url::Url;

use crate::bridge::{self, Batch, Pump};
use crate::credentials::{self, SavedServer};
use crate::timeline::{self, Row};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    None,
    Thread(ThreadId),
    /// A new thread in this project; it is created by the first send.
    Draft(ProjectId),
}

/// Emitted when the open thread changes, so the composer can reset.
pub struct SelectionChanged;

pub struct Session {
    pub connection: Connection,
    pub server_url: Option<SharedString>,
    client: Option<Client>,
    pub providers: Vec<ServerProvider>,
    /// The server's environment label, shown on every sidebar card.
    pub environment_label: Option<String>,
    pub shell: ShellState,
    pub selection: Selection,
    pub thread: Entity<ThreadModel>,
    pub collapsed: HashSet<ProjectId>,
    /// The permission mode a new thread starts in (the draft's "Full access" control).
    pub draft_runtime_mode: RuntimeMode,
    /// The last failed action, shown until the next one.
    pub notice: Option<SharedString>,
    /// Connection-lifetime work; dropping it unsubscribes.
    streams: Vec<Pump>,
    connection_tasks: Vec<Task<()>>,
    /// One-shot requests (pairing, commands).
    tasks: Vec<Task<()>>,
}

impl EventEmitter<SelectionChanged> for Session {}

impl Session {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let thread = cx.new(|_| ThreadModel::new());
        let mut session = Self {
            connection: Connection::Pairing {
                error: None,
                busy: false,
            },
            server_url: None,
            client: None,
            providers: Vec::new(),
            environment_label: None,
            shell: ShellState::default(),
            selection: Selection::None,
            thread,
            collapsed: HashSet::new(),
            draft_runtime_mode: RuntimeMode::FullAccess,
            notice: None,
            streams: Vec::new(),
            connection_tasks: Vec::new(),
            tasks: Vec::new(),
        };
        if let Some(saved) = credentials::load() {
            session.connect(saved, cx);
        }
        session
    }

    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    /// Pairs with `pairing` (a pairing link, or a bare code with `url`), saves the credential,
    /// and connects.
    pub fn pair(&mut self, url: String, pairing: String, cx: &mut Context<Self>) {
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
                    error: Some("Enter the server URL and a pairing link or code.".into()),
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
        self.tasks.push(cx.spawn(async move |this, cx| {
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
        }));
    }

    pub fn connect(&mut self, saved: SavedServer, cx: &mut Context<Self>) {
        self.disconnect();
        let Ok(base) = Url::parse(&saved.url) else {
            credentials::clear();
            return;
        };
        self.server_url = Some(saved.url.clone().into());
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
        self.disconnect();
        self.connection = Connection::Pairing {
            error: None,
            busy: false,
        };
        cx.notify();
    }

    fn disconnect(&mut self) {
        self.streams.clear();
        self.connection_tasks.clear();
        self.client = None;
        self.shell = ShellState::default();
        self.providers.clear();
    }

    fn connected(&mut self, client: Client, cx: &mut Context<Self>) {
        self.connection = Connection::Connected;
        let mut status = client.status();
        self.connection_tasks.push(cx.spawn(async move |this, cx| {
            while status.changed().await.is_ok() {
                let current = *status.borrow_and_update();
                let alive = this
                    .update(cx, |this, cx| {
                        this.connection = match current {
                            ConnectionStatus::Connected => Connection::Connected,
                            ConnectionStatus::Reconnecting => Connection::Reconnecting,
                            ConnectionStatus::Closed => {
                                Connection::Failed("Disconnected from the server.".into())
                            }
                        };
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));
        match client.subscribe_server_config() {
            Ok(config) => {
                let (pump, mut batches) = bridge::pump(config);
                self.streams.push(pump);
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
        match client.subscribe_shell() {
            Ok(shell) => {
                let (pump, mut batches) = bridge::pump(shell);
                self.streams.push(pump);
                self.connection_tasks.push(cx.spawn(async move |this, cx| {
                    while let Some(batch) = batches.recv().await {
                        if this
                            .update(cx, |this, cx| this.apply_shell(batch, cx))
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
        if let Selection::Thread(id) = self.selection.clone() {
            self.open_thread(id, cx);
        }
        cx.notify();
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
                        self.environment_label = Some(config.environment.label.clone());
                        self.providers = config.providers;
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
            cx.notify();
        }
    }

    fn apply_shell(&mut self, batch: Batch<ShellStreamItem>, cx: &mut Context<Self>) {
        let mut changed = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(item)) => changed |= self.shell.apply(item),
                Ok(StreamEvent::Resubscribed) => self.shell.resubscribed(),
                Err(CallError::Refused(status)) => {
                    // The server refused the credential on reconnect (401/403) or the protocol
                    // (426): the client gave up for good, so pair again.
                    credentials::clear();
                    self.disconnect();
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
                Err(CallError::Decode(error)) => {
                    self.notice = Some(format!("Skipped a shell update: {error}").into());
                }
                Err(error) => self.notice = Some(error.to_string().into()),
            }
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
            cx.notify();
        }
    }

    pub fn select_thread(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        if self.selection == Selection::Thread(id.clone()) {
            return;
        }
        self.selection = Selection::Thread(id.clone());
        self.notice = None;
        self.open_thread(id, cx);
        cx.emit(SelectionChanged);
        cx.notify();
    }

    pub fn start_draft(&mut self, project_id: ProjectId, cx: &mut Context<Self>) {
        self.selection = Selection::Draft(project_id);
        self.notice = None;
        self.thread.update(cx, ThreadModel::close);
        cx.emit(SelectionChanged);
        cx.notify();
    }

    /// The project for a new thread: the open thread's, else the first listed.
    pub fn current_project(&self, cx: &App) -> Option<ProjectId> {
        match &self.selection {
            Selection::Draft(project) => Some(project.clone()),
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

    pub fn toggle_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(project_id) {
            self.collapsed.insert(project_id.to_owned());
        }
        cx.notify();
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

    pub fn project_root(&self, project_id: &str) -> Option<String> {
        self.shell
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .map(|project| project.workspace_root.clone())
    }

    /// Sends the composer text: a turn on the open thread, or a new thread from a draft.
    pub fn send(&mut self, text: String, model: Option<ModelSelection>, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.notice = None;
        match self.selection.clone() {
            Selection::Thread(thread_id) => {
                let mut dispatch = MessageDispatch::new(thread_id, text);
                let current = self
                    .thread
                    .read(cx)
                    .detail
                    .as_ref()
                    .map(|detail| detail.thread.model_selection.clone());
                if model.is_some() && model != current {
                    dispatch.model_selection = model;
                }
                self.run_command(client, Command::MessageDispatch(dispatch), cx);
            }
            Selection::Draft(project_id) => {
                let Some(model) = model else {
                    self.notice = Some("Pick a model first.".into());
                    cx.notify();
                    return;
                };
                self.launch(client, project_id, text, model, cx);
            }
            Selection::None => {}
        }
    }

    fn launch(
        &mut self,
        client: Client,
        project_id: ProjectId,
        text: String,
        model: ModelSelection,
        cx: &mut Context<Self>,
    ) {
        let thread_id = new_id();
        let title: String = text
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(60)
            .collect();
        let launch = ThreadLaunch {
            command_id: new_id(),
            creation_source: Some(CreationSource::Web),
            thread_id: Some(thread_id.clone()),
            project_id,
            title,
            generate_title: Some(true),
            model_selection: model,
            runtime_mode: self.draft_runtime_mode,
            interaction_mode: InteractionMode::Default,
            workspace_strategy: WorkspaceStrategy::Root { branch: None },
            initial_message: Some(InitialMessage {
                message_id: Some(new_id()),
                text,
                attachments: Vec::new(),
                extra: Extra::new(),
            }),
            extra: Extra::new(),
        };
        self.thread
            .update(cx, |thread, cx| thread.set_busy(true, cx));
        let request = bridge::spawn(async move { client.launch_thread(&launch).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                this.thread
                    .update(cx, |thread, cx| thread.set_busy(false, cx));
                match result {
                    Some(Ok(launched)) => {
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
                        this.thread.update(cx, |thread, cx| {
                            thread.open(launched.thread_id, root, client, Some(seed), cx);
                        });
                        cx.emit(SelectionChanged);
                    }
                    Some(Err(error)) => this.notice = Some(error.to_string().into()),
                    None => {}
                }
                cx.notify();
            });
        }));
    }

    /// Cycles the draft's permission mode (`runtimeModeConfig.ts` order).
    pub fn cycle_draft_runtime_mode(&mut self, cx: &mut Context<Self>) {
        self.draft_runtime_mode = match self.draft_runtime_mode {
            RuntimeMode::FullAccess => RuntimeMode::ApprovalRequired,
            RuntimeMode::ApprovalRequired => RuntimeMode::AutoAcceptEdits,
            RuntimeMode::AutoAcceptEdits => RuntimeMode::Auto,
            RuntimeMode::Auto => RuntimeMode::FullAccess,
        };
        cx.notify();
    }

    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(command) = self.thread.read(cx).detail.as_ref().and_then(|detail| {
            let run = detail.active_run()?;
            Some(Command::RunInterrupt {
                command_id: new_id(),
                thread_id: detail.thread.id.clone(),
                run_id: run.id.clone(),
                reason: None,
                hold_queue: Some(true),
            })
        }) else {
            return;
        };
        self.run_command(client, command, cx);
    }

    pub fn respond_approval(
        &mut self,
        request_id: String,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let (Some(client), Some(thread_id)) = (self.client.clone(), self.open_thread_id(cx)) else {
            return;
        };
        let respond = RuntimeRequestRespond::approval(thread_id, request_id, decision);
        self.run_command(client, Command::RuntimeRequestRespond(respond), cx);
    }

    pub fn answer(
        &mut self,
        request_id: String,
        answers: Map<String, Value>,
        cx: &mut Context<Self>,
    ) {
        let (Some(client), Some(thread_id)) = (self.client.clone(), self.open_thread_id(cx)) else {
            return;
        };
        let respond = RuntimeRequestRespond::answers(thread_id, request_id, answers);
        self.run_command(client, Command::RuntimeRequestRespond(respond), cx);
    }

    fn open_thread_id(&self, cx: &App) -> Option<ThreadId> {
        self.thread.read(cx).thread_id.clone()
    }

    fn run_command(&mut self, client: Client, command: Command, cx: &mut Context<Self>) {
        let request = bridge::spawn(async move { client.dispatch(&command).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            if let Some(Err(error)) = request.await {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(error.to_string().into());
                    cx.notify();
                });
            }
        }));
        // Finished one-shot tasks are cheap; drop them once the list grows.
        if self.tasks.len() > 64 {
            self.tasks.drain(..32);
        }
    }

    /// Providers a turn can use: enabled, installed and with models.
    pub fn usable_providers(&self) -> impl Iterator<Item = &ServerProvider> {
        self.providers.iter().filter(|provider| {
            provider.enabled && provider.installed && !provider.models.is_empty()
        })
    }
}

fn pairing_error(error: &http::HttpRequestError) -> String {
    match error {
        http::HttpRequestError::Status { status, .. } if status.as_u16() == 401 => {
            "That pairing code was not accepted. Mint a new one and try again.".into()
        }
        other => format!("Pairing failed: {other}"),
    }
}

/// The open thread: its live detail, the derived timeline rows and the list state.
pub struct ThreadModel {
    pub thread_id: Option<ThreadId>,
    pub detail: Option<ThreadDetail>,
    /// What the list shows, derived from `detail` (see [`timeline::derive`]).
    pub rows: Vec<Row>,
    signatures: Vec<(Row, String)>,
    /// Expanded folds and work groups, by key.
    pub expanded: HashSet<String>,
    pub workspace_root: String,
    pub list: ListState,
    pub error: Option<SharedString>,
    /// A launch is in flight.
    pub busy: bool,
    client: Option<Client>,
    pump: Option<Pump>,
    task: Option<Task<()>>,
    /// Repaints the "Working for" row once a second, only while a run is live.
    ticker: Option<Task<()>>,
}

impl ThreadModel {
    fn new() -> Self {
        Self {
            thread_id: None,
            detail: None,
            rows: Vec::new(),
            signatures: Vec::new(),
            expanded: HashSet::new(),
            workspace_root: String::new(),
            list: new_list_state(0),
            error: None,
            busy: false,
            client: None,
            pump: None,
            task: None,
            ticker: None,
        }
    }

    fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        self.busy = busy;
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.pump = None;
        self.task = None;
        self.ticker = None;
        self.thread_id = None;
        self.detail = None;
        self.rows.clear();
        self.signatures.clear();
        self.expanded.clear();
        self.error = None;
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
        self.close(cx);
        self.thread_id = Some(id.clone());
        self.workspace_root = workspace_root;
        self.client = client.clone();
        if let Some(seed) = seed {
            self.detail = Some(ThreadDetail::from_snapshot(seed));
            self.rederive(cx);
        }
        let Some(client) = client else {
            return;
        };
        match client.subscribe_thread(&id) {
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
        cx.notify();
    }

    fn apply(&mut self, batch: Batch<ThreadStreamItem>, cx: &mut Context<Self>) {
        let mut change = ThreadChange::default();
        let mut resync = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(item)) => match (&mut self.detail, item) {
                    (detail @ None, ThreadStreamItem::Snapshot(snapshot)) => {
                        *detail = Some(ThreadDetail::from_snapshot(*snapshot));
                        change.merge(ThreadChange {
                            rows: RowsChange::Reset,
                            meta: true,
                        });
                    }
                    (Some(detail), item) => match detail.apply(item) {
                        Ok(next) => change.merge(next),
                        Err(NeedsResync) => resync = true,
                    },
                    (None, _) => {}
                },
                Ok(StreamEvent::Resubscribed) => {}
                Err(error) => {
                    self.error = Some(error.to_string().into());
                    change.meta = true;
                }
            }
        }
        if resync && let Some(id) = self.thread_id.clone() {
            let (root, client) = (self.workspace_root.clone(), self.client.clone());
            self.open(id, root, client, None, cx);
            return;
        }
        if change.is_empty() {
            return;
        }
        self.rederive(cx);
        cx.notify();
    }

    /// Re-derives the rows and splices only the ones that changed into the list.
    fn rederive(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else {
            return;
        };
        let rows = timeline::derive(
            detail,
            &timeline::Context {
                expanded: &self.expanded,
            },
        );
        let signatures = timeline::signatures(&rows, detail);
        if self.list.item_count() != self.signatures.len() {
            self.list.reset(rows.len());
        } else if let Some((old, new_len)) = timeline::diff(&self.signatures, &signatures) {
            self.list.splice(old, new_len);
        }
        self.rows = rows;
        self.signatures = signatures;
        self.ensure_ticker(cx);
    }

    /// Opens or closes a fold or work group.
    pub fn toggle(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
        self.rederive(cx);
        cx.notify();
    }

    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        let live = self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.active_run().is_some());
        if !live {
            self.ticker = None;
            return;
        }
        if self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep = this
                    .update(cx, |this, cx| {
                        let Some(ix) = this
                            .rows
                            .iter()
                            .position(|row| matches!(row, Row::Working { .. }))
                        else {
                            return false;
                        };
                        this.list.splice(ix..ix + 1, 1);
                        cx.notify();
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
