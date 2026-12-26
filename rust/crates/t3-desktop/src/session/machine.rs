//! The servers this app is paired with. Each [`Machine`] is what one server last said about
//! itself; its [`Link`] is the live connection behind it. [`t3_client::Client`] alone decides when
//! to retry, and [`Session`] alone starts and drops links, so no view owns a connection.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::{Context, SharedString, Task};
use serde_json::Value;
use t3_client::store::{NeedsResync, ShellState};
use t3_client::t3_protocol::common::{ModelSelection, ProjectId, ThreadId};
use t3_client::t3_protocol::config::{
    ProviderStatus, ServerConfigEvent, ServerConfigStreamEvent, ServerProvider,
};
use t3_client::t3_protocol::http::EnvironmentCapabilities;
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey, ShellStreamItem};
use t3_client::{CallError, Client, ConnectOptions, ConnectionStatus, StreamEvent};
use tokio::sync::watch;
use url::Url;

use super::grants::Grants;
use super::{Pairing, Selection, SelectionChanged, Session, ThreadModel, parse_favorites};
use crate::bridge::{self, Batch, Pump};
use crate::environments::{self, SavedEnvironment};

/// The web app waits this long before it calls a dropped socket "reconnecting", and this long
/// before it offers to switch the machine off.
const RECONNECT_WARNING_GRACE: Duration = Duration::from_secs(2);
const DISCONNECT_DELAY: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Machine {
    /// Names the server in this process; its rows in the shell carry it.
    pub key: ServerKey,
    pub saved: SavedEnvironment,
    pub status: ConnectionStatus,
    /// Set once the server has answered, and kept while it is away.
    client: Option<Client>,
    /// Closes with the connection, which ends commands still waiting to be sent again.
    open: Option<watch::Receiver<()>>,
    /// The origin and token in use, for HTTP and WebSocket media (device frames).
    media: Option<(Url, String)>,
    /// What the credential in use may do.
    pub grants: Grants,
    pub providers: Vec<ServerProvider>,
    pub capabilities: Option<EnvironmentCapabilities>,
    /// The server's resolved keybindings (defaults merged with the user's overrides).
    pub keybindings: Option<Vec<Value>>,
    /// `settings.favorites` as `(provider instance, model slug)`, in the order they were added.
    pub favorites: Vec<(String, String)>,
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
    /// The machine has been away longer than the grace period.
    pub reconnect_warning: bool,
    /// It has been away so long that switching it off is worth offering.
    pub long_away: bool,
    /// The repositories it is cloning (`subscribeProjectClones`).
    pub clones: Vec<Value>,
    /// The icons of the MCP servers T3 serves, by lowercase name, once asked for.
    pub(super) tool_server_icons: Option<HashMap<String, String>>,
}

/// `EnvironmentMachineKind`, with `ENVIRONMENT_MACHINE_KIND_LABELS`.
pub const MACHINE_KINDS: [(&str, &str); 7] = [
    ("server", "Server"),
    ("cloud", "Cloud VM"),
    ("linux", "Linux/WSL"),
    ("desktop", "Desktop"),
    ("laptop", "Laptop"),
    ("mac-mini", "Mini PC"),
    ("mac-studio", "Workstation"),
];

pub fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "cloud" => "cloud",
        "linux" => "machine-linux",
        "desktop" => "monitor",
        "laptop" => "laptop",
        "mac-mini" => "machine-mac-mini",
        "mac-studio" => "machine-mac-studio",
        _ => "server",
    }
}

impl Machine {
    fn new(key: ServerKey, saved: SavedEnvironment) -> Self {
        Self {
            key,
            saved,
            status: ConnectionStatus::Closed,
            client: None,
            open: None,
            media: None,
            grants: Grants::default(),
            providers: Vec::new(),
            capabilities: None,
            keybindings: None,
            favorites: Vec::new(),
            snooze_presets: None,
            server_settings: Value::Null,
            server_config: Value::Null,
            new_projects_root: None,
            add_project_base_directory: None,
            reconnect_warning: false,
            long_away: false,
            clones: Vec::new(),
            tool_server_icons: None,
        }
    }

    /// Stands in while no server is paired.
    pub(super) fn none() -> Self {
        Self::new(0, SavedEnvironment::default())
    }

    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    /// What sending a command takes, once the server has answered.
    pub(super) fn commands(&self) -> Option<(Client, watch::Receiver<()>)> {
        self.client.clone().zip(self.open.clone())
    }

    pub fn media(&self) -> Option<&(Url, String)> {
        self.media.as_ref()
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.status, ConnectionStatus::Connected { .. })
    }

    pub fn is_connecting(&self) -> bool {
        matches!(
            self.status,
            ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. }
        )
    }

    /// Why the machine can't be reached, as far as is known.
    pub fn failure(&self) -> Option<SharedString> {
        match &self.status {
            ConnectionStatus::Blocked(error)
            | ConnectionStatus::Reconnecting {
                failure: Some(error),
                ..
            } => Some(error.detail.clone().into()),
            _ => None,
        }
    }

    pub fn environment_id(&self) -> Option<&str> {
        self.saved.id.as_deref()
    }

    pub fn environment_label(&self) -> &str {
        &self.saved.label
    }

    pub fn server_version(&self) -> Option<&str> {
        self.server_config["environment"]["serverVersion"].as_str()
    }

    /// `resolveVersionMismatch`: its version, when it is behind this app's.
    pub fn outdated_version(&self) -> Option<&str> {
        let number = |version: &str| {
            let core = version.split(['-', '+']).next()?;
            let parts: Option<Vec<u64>> = core.split('.').map(|part| part.parse().ok()).collect();
            parts.filter(|parts| parts.len() == 3)
        };
        let version = self.server_version()?;
        (number(version)? < number(crate::VERSION)?).then_some(version)
    }

    /// The address in use while connected.
    pub fn route_in_use(&self) -> Option<&Url> {
        match &self.status {
            ConnectionStatus::Connected { route, .. } => Some(route),
            _ => None,
        }
    }

    /// Whether this address refused the credential saved for it on the last attempt.
    pub fn is_refused(&self, url: &str) -> bool {
        match &self.status {
            ConnectionStatus::Connected { refused, .. } => {
                (refused.iter()).any(|route| environments::same_address(route.as_str(), url))
            }
            _ => false,
        }
    }

    /// `resolveEnvironmentMachineKind`: the picked icon, else the detected kind of machine.
    pub fn kind(&self) -> &str {
        let detected = &self.server_config["environment"]["platform"]["machine"];
        self.server_settings["environmentIcon"]
            .as_str()
            .or_else(|| detected.as_str())
            .unwrap_or("server")
    }

    /// `EnvironmentMachineIcon`.
    pub fn icon(&self) -> &'static str {
        kind_icon(self.kind())
    }

    /// The address in use, else the first saved one.
    pub fn server_url(&self) -> Option<SharedString> {
        let used = self.media.as_ref().map(|(base, _)| base.to_string());
        used.or_else(|| Some(self.saved.routes.first()?.url.clone()))
            .map(Into::into)
    }

    /// The host and port of [`Self::server_url`].
    pub fn address(&self) -> Option<String> {
        let url = Url::parse(&self.server_url()?).ok()?;
        let host = url.host_str()?;
        Some(match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        })
    }

    /// Whether the server runs on this computer, so it can read the paths this app sees.
    pub fn is_local(&self) -> bool {
        self.server_url()
            .and_then(|url| Url::parse(&url).ok())
            .is_some_and(|url| environments::is_loopback(&url))
    }

    /// `config.scratchWorkspaceRoot`: absent while threads without a project are off.
    pub fn scratch_root(&self) -> Option<&str> {
        self.server_config["scratchWorkspaceRoot"].as_str()
    }

    pub fn finds_in_threads(&self) -> bool {
        self.server_config["threadFind"] == Value::Bool(true)
    }

    /// `isScratchProject`: the "No project" project lives at the scratch workspace root.
    pub fn is_scratch_project(&self, project: &ProjectShell) -> bool {
        self.scratch_root().is_some_and(|root| {
            project.workspace_root.trim_end_matches('/') == root.trim_end_matches('/')
        })
    }

    /// A capability the server advertises.
    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.extra.get(capability))
            == Some(&Value::Bool(true))
    }

    /// `offersLinkedEnvironments`.
    pub fn offers_linked_environments(&self) -> bool {
        let policy = &self.server_config["managedPolicy"]["limits"]["linkedEnvironments"];
        self.supports("peerLinks") && *policy != Value::Bool(false)
    }

    /// `managedTelemetryOffMessage`: an administrator turned product usage data off.
    pub fn telemetry_off(&self) -> Option<String> {
        let policy = &self.server_config["managedPolicy"];
        let organization = policy["organization"].as_str()?;
        (policy["limits"]["telemetry"] == Value::Bool(false)).then(|| {
            tr!(
                "{organization} turned off product usage data.",
                organization
            )
        })
    }

    /// The server's Thread groups setting (Settings → Labs).
    pub fn thread_groups(&self) -> bool {
        self.server_settings["threadGroupsEnabled"] == Value::Bool(true)
    }

    /// Whether the settings leave the provider on, here or in one project. A status keeps saying
    /// so for a while after it was turned off, and names providers only one project uses.
    pub fn has_on(&self, provider: &ServerProvider, project: Option<&ProjectId>) -> bool {
        is_on(&self.server_settings, provider, project)
    }

    /// Providers a turn can use: on, installed and with models.
    pub fn usable_providers(&self) -> impl Iterator<Item = &ServerProvider> {
        self.providers.iter().filter(|provider| {
            self.has_on(provider, None) && provider.installed && !provider.models.is_empty()
        })
    }

    /// The model new work starts with when none is saved
    /// (`resolveProjectDefaultProviderModelSelection`).
    pub fn automatic_model(&self, project: Option<&ProjectId>) -> Option<ModelSelection> {
        automatic_model(&self.providers, |provider| self.has_on(provider, project))
    }

    /// Applies one config event; whether anything a view reads changed.
    pub(super) fn apply(&mut self, event: ServerConfigEvent) -> bool {
        match event {
            ServerConfigEvent::Snapshot { config }
            | ServerConfigEvent::CompactSnapshot { config } => {
                let mut next = serde_json::to_value(&config).unwrap_or_default();
                for stream_only in ["usageLimitSources", "hostPressure"] {
                    next[stream_only] = self.server_config[stream_only].take();
                }
                self.server_config = next;
                if let Some(settings) = config.settings {
                    self.apply_settings(settings);
                }
                self.capabilities = Some(config.environment.capabilities);
                self.keybindings = Some(config.keybindings);
                self.new_projects_root = config
                    .extra
                    .get("newProjectsRoot")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.providers = config.providers;
            }
            ServerConfigEvent::KeybindingsUpdated { payload } => {
                if let Some(issues) = payload.get("issues") {
                    self.server_config["issues"] = issues.clone();
                }
                let Some(resolved) = payload["keybindings"].as_array() else {
                    return false;
                };
                self.keybindings = Some(resolved.clone());
            }
            ServerConfigEvent::SettingsUpdated { payload } => {
                self.apply_settings(payload["settings"].clone());
            }
            ServerConfigEvent::ProviderStatuses { payload } => self.providers = payload.providers,
            ServerConfigEvent::UsageLimitSourcesUpdated { mut payload } => {
                self.server_config["usageLimitSources"] = payload["sources"].take();
            }
            ServerConfigEvent::HostPressureUpdated { payload } => {
                if self.server_config["hostPressure"] == payload {
                    return false;
                }
                self.server_config["hostPressure"] = payload;
            }
            _ => return false,
        }
        true
    }

    fn apply_settings(&mut self, settings: Value) {
        if !settings.is_object() {
            return;
        }
        self.favorites = parse_favorites(&settings);
        self.snooze_presets = settings.get("snoozePresets").cloned();
        self.add_project_base_directory = settings
            .get("addProjectBaseDirectory")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.server_settings = settings;
    }
}

/// A machine's live connection. Dropping it unsubscribes, and closes the socket once nothing else
/// holds the client.
pub(super) struct Link {
    pub client: Client,
    _open: watch::Sender<()>,
    shell: Option<(Pump, Task<()>)>,
    grace: Option<Task<()>>,
    /// Asks what the credential in use may do.
    grants: Option<Task<()>>,
    pub(super) clones: Option<(Pump, Task<()>)>,
    /// Waits to write down what the machine sent.
    pub(super) keep: Option<Task<()>>,
    _config: Option<(Pump, Task<()>)>,
    _status: Task<()>,
}

/// The session reads as the machine its open thread or draft is on.
impl Deref for Session {
    type Target = Machine;

    fn deref(&self) -> &Machine {
        self.machine(self.current)
    }
}

impl DerefMut for Session {
    fn deref_mut(&mut self) -> &mut Machine {
        self.machine_mut(self.current)
    }
}

impl Session {
    pub fn machine(&self, key: ServerKey) -> &Machine {
        self.machines
            .iter()
            .find(|machine| machine.key == key)
            .unwrap_or(&self.no_machine)
    }

    pub fn machine_mut(&mut self, key: ServerKey) -> &mut Machine {
        match self.machines.iter_mut().find(|machine| machine.key == key) {
            Some(machine) => Rc::make_mut(machine),
            None => Rc::make_mut(&mut self.no_machine),
        }
    }

    pub fn machine_by_id(&self, environment_id: &str) -> Option<&Machine> {
        self.machines
            .iter()
            .find(|machine| machine.environment_id() == Some(environment_id))
            .map(Rc::as_ref)
    }

    /// The machine a thread runs on; the current one for a thread the shell doesn't list.
    pub fn machine_of_thread(&self, id: &str) -> &Machine {
        match self.shell.threads.get(id) {
            Some(thread) => self.machine(thread.server),
            None => self,
        }
    }

    pub fn machine_of_project(&self, id: &str) -> &Machine {
        match self.shell.projects.iter().find(|project| project.id == id) {
            Some(project) => self.machine(project.server),
            None => self,
        }
    }

    /// The machine whose keybindings apply everywhere: this computer's, else the first saved.
    pub fn primary(&self) -> &Machine {
        let mut on = self.machines.iter().filter(|machine| machine.saved.enabled);
        on.clone()
            .find(|machine| machine.saved.own)
            .or_else(|| on.clone().find(|machine| machine.saved.is_loopback()))
            .or_else(|| on.next())
            .map_or(&*self.no_machine, Rc::as_ref)
    }

    /// Every machine, pinned ones first.
    pub fn listed_machines(&self) -> Vec<&Machine> {
        let mut machines: Vec<&Machine> = self.machines.iter().map(Rc::as_ref).collect();
        machines.sort_by_key(|machine| !machine.saved.pinned);
        machines
    }

    /// `settingsScopeEnvironmentLabel`: the address tells machines with the same name apart.
    pub fn distinct_label(&self, machine: &Machine) -> String {
        let label = &machine.saved.label;
        let shared = (self.machines.iter())
            .any(|other| other.key != machine.key && other.saved.label == *label);
        match machine.address().filter(|_| shared) {
            Some(address) => format!("{label} · {address}"),
            None => label.clone(),
        }
    }

    /// Whether any machine has Thread groups on, so the lists show the groups of its threads.
    pub fn lists_groups(&self) -> bool {
        self.machines.iter().any(|machine| machine.thread_groups())
    }

    /// `useWorkflowEnvironmentIds`: the connected machines with workflows on in Labs.
    pub fn workflow_machines(&self) -> impl Iterator<Item = &Machine> {
        (self.machines.iter().map(AsRef::as_ref)).filter(|machine: &&Machine| {
            machine.is_connected() && machine.server_settings["workflowsEnabled"] == true
        })
    }

    pub fn has_several_machines(&self) -> bool {
        self.machines.len() > 1
    }

    pub(super) fn load_machines(&mut self, cx: &mut Context<Self>) {
        let mut saved = environments::load();
        let own = crate::local_server::status(cx);
        if own.is_none() {
            saved.retain(|saved| !saved.own);
        } else if !saved.iter().any(|saved| saved.own) {
            let mut this_computer = SavedEnvironment::default();
            this_computer.own = true;
            saved.insert(0, this_computer);
        }
        for saved in saved {
            self.add_machine(saved, cx);
        }
        if let Some(status) = own {
            Self::follow_own_server(status, cx);
        }
        self.current = self.primary().key;
        self.restore_kept(cx);
    }

    fn follow_own_server(
        mut status: watch::Receiver<crate::local_server::Status>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            loop {
                let now = status.borrow_and_update().clone();
                if let crate::local_server::Status::Ready(access) = now {
                    let known = this.update(cx, |this, cx| this.reach_own_server(access, cx));
                    if known.is_err() {
                        return;
                    }
                }
                if status.changed().await.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// This computer's server is ready, at first or again.
    fn reach_own_server(&mut self, access: crate::local_server::Access, cx: &mut Context<Self>) {
        // It may have been paired with by hand before the app ran it itself.
        let same = |machine: &Machine| {
            !machine.saved.own && machine.environment_id() == Some(&access.environment_id)
        };
        let paired = self.machines.iter().find(|machine| same(machine));
        if let Some(key) = paired.map(|machine| machine.key) {
            self.unlink(key, cx);
            self.machines.retain(|machine| machine.key != key);
        }
        let own = self.machines.iter().find(|machine| machine.saved.own);
        let Some(key) = own.map(|machine| machine.key) else {
            return;
        };
        let saved = &mut self.machine_mut(key).saved;
        saved.id = Some(access.environment_id);
        saved.label = access.label;
        saved.routes = vec![environments::SavedRoute {
            url: access.url.to_string(),
            token: access.token,
        }];
        if self.links.contains_key(&key) {
            self.routes_changed(key);
            self.retry(key, cx);
        } else {
            self.link(key, cx);
        }
        self.save_machines(cx);
    }

    fn add_machine(&mut self, saved: SavedEnvironment, cx: &mut Context<Self>) -> ServerKey {
        self.last_key += 1;
        let key = self.last_key;
        let enabled = saved.enabled;
        self.machines.push(Rc::new(Machine::new(key, saved)));
        if enabled {
            self.link(key, cx);
        }
        key
    }

    /// Opens a machine's connection. Everything it streams waits for the socket, so nothing here
    /// depends on the server being up.
    fn link(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        let saved = &self.machine(key).saved;
        if saved.own && saved.routes.is_empty() {
            self.machine_mut(key).status = ConnectionStatus::Connecting;
            return;
        }
        let options = ConnectOptions {
            environment_id: saved.id.clone(),
            routes: saved.client_routes(),
            ..ConnectOptions::default()
        };
        let client = bridge::start(options);
        let (open, closed) = watch::channel(());
        let machine = self.machine_mut(key);
        machine.status = ConnectionStatus::Connecting;
        machine.open = Some(closed);
        let mut status = client.status();
        let watch = cx.spawn(async move |this, cx| {
            loop {
                let current = status.borrow_and_update().clone();
                let alive = this.update(cx, |this, cx| this.status_changed(key, current, cx));
                if alive.is_err() || status.changed().await.is_err() {
                    break;
                }
            }
        });
        let config = client.subscribe_server_config().ok().map(|config| {
            let (pump, mut batches) = bridge::pump(config);
            let task = cx.spawn(async move |this, cx| {
                while let Some(batch) = batches.recv().await {
                    let applied = this.update(cx, |this, cx| this.apply_config(key, batch, cx));
                    if applied.is_err() {
                        break;
                    }
                }
            });
            (pump, task)
        });
        let link = Link {
            client,
            _open: open,
            shell: None,
            grace: None,
            grants: None,
            clones: None,
            keep: None,
            _config: config,
            _status: watch,
        };
        self.links.insert(key, link);
        self.subscribe_shell(key, cx);
        self.config_version += 1;
        cx.notify();
    }

    /// Closes a machine's connection and drops its rows.
    fn unlink(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        self.links.remove(&key);
        self.shell.remove_server(key);
        self.shell_version += 1;
        self.config_version += 1;
        let machine = self.machine_mut(key);
        *machine = Machine {
            server_config: std::mem::take(&mut machine.server_config),
            server_settings: std::mem::take(&mut machine.server_settings),
            ..Machine::new(key, machine.saved.clone())
        };
        self.leave_missing(key, cx);
        cx.notify();
    }

    /// Moves off an open thread or draft whose machine went away.
    fn leave_missing(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        if self.current == key {
            self.close_open(cx);
        }
    }

    /// Closes the open thread or draft for the first draft of the app.
    pub(super) fn close_open(&mut self, cx: &mut Context<Self>) {
        self.thread.update(cx, ThreadModel::close);
        self.responding.clear();
        self.interrupting = None;
        self.open_visit = None;
        self.last_visit = None;
        self.side_chat = None;
        self.selection = Selection::None;
        self.current = self.primary().key;
        cx.emit(SelectionChanged);
        self.open_first_draft(cx);
    }

    fn status_changed(&mut self, key: ServerKey, status: ConnectionStatus, cx: &mut Context<Self>) {
        if self.machine(key).status == status && self.machine(key).client.is_some() {
            return;
        }
        let client = self.links.get(&key).map(|link| link.client.clone());
        let machine = self.machine_mut(key);
        machine.status = status;
        let mut first = false;
        if let ConnectionStatus::Connected { route, .. } = &machine.status {
            first = machine.client.is_none();
            machine.client = client;
            machine.media = machine
                .saved
                .token_for(route)
                .map(|token| (route.clone(), token.to_owned()));
        }
        if machine.saved.own
            && matches!(&machine.status, ConnectionStatus::Blocked(error) if error.is_refusal())
        {
            crate::local_server::renew(cx);
        }
        let connected = machine.is_connected();
        if connected {
            machine.reconnect_warning = false;
            machine.long_away = false;
        }
        let grants = connected.then(|| self.read_grants(key, cx)).flatten();
        if let Some(link) = self.links.get_mut(&key) {
            link.grants = grants;
            if connected {
                link.grace = None;
            } else if link.grace.is_none() {
                link.grace = Some(cx.spawn(async move |this, cx| {
                    let timer = cx.background_executor().clone();
                    timer.timer(RECONNECT_WARNING_GRACE).await;
                    let _ = this.update(cx, |this, cx| {
                        this.machine_mut(key).reconnect_warning = true;
                        cx.notify();
                    });
                    timer
                        .timer(DISCONNECT_DELAY - RECONNECT_WARNING_GRACE)
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        this.machine_mut(key).long_away = true;
                        cx.notify();
                    });
                }));
            }
        }
        if first {
            self.pairing = Pairing::default();
            if key == self.current
                && let Selection::Thread(id) = self.selection.clone()
            {
                self.open_thread(id, cx);
            }
        }
        self.open_first_draft(cx);
        cx.notify();
    }

    fn apply_config(
        &mut self,
        key: ServerKey,
        batch: Batch<ServerConfigStreamEvent>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        let mut keys_changed = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(event)) => {
                    let described = match &event.event {
                        ServerConfigEvent::Snapshot { config }
                        | ServerConfigEvent::CompactSnapshot { config } => {
                            let environment = &config.environment;
                            Some((
                                environment.environment_id.clone(),
                                environment.label.clone(),
                            ))
                        }
                        _ => None,
                    };
                    keys_changed |= described.is_some()
                        || matches!(event.event, ServerConfigEvent::KeybindingsUpdated { .. });
                    changed |= self.machine_mut(key).apply(event.event);
                    if let Some((id, label)) = described {
                        self.learn(key, id, label, cx);
                        self.follow_clones(key, cx);
                    }
                }
                Ok(StreamEvent::Resubscribed) => {}
                Err(error) => self.report(Some(error.to_string().into()), cx),
            }
        }
        if keys_changed
            && key == self.primary().key
            && let Some(keybindings) = &self.machine(key).keybindings
        {
            crate::keybindings::apply(keybindings, cx);
        }
        if changed {
            if key == self.current {
                let streams = self.supports("commandOutputStreaming");
                self.thread
                    .update(cx, |thread, cx| thread.stream_output(streams, cx));
            }
            self.config_version += 1;
            self.keep_soon(key, cx);
            cx.notify();
        }
    }

    /// Follows the server's own name, and the id of a server paired before ids were saved.
    fn learn(&mut self, key: ServerKey, id: String, label: String, cx: &mut Context<Self>) {
        let machine = self.machine_mut(key);
        if machine.saved.id.as_ref() == Some(&id) && machine.saved.label == label {
            return;
        }
        machine.saved.id = Some(id);
        machine.saved.label = label;
        self.routes_changed(key);
        self.save_machines(cx);
    }

    fn routes_changed(&self, key: ServerKey) {
        let saved = &self.machine(key).saved;
        if let Some(link) = self.links.get(&key) {
            link.client
                .set_routes(saved.client_routes(), saved.id.clone());
        }
    }

    pub(super) fn save_machines(&mut self, cx: &mut Context<Self>) {
        let saved: Vec<_> = self.machines.iter().map(|machine| &machine.saved).collect();
        if let Err(error) = environments::save(&saved) {
            crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Error,
                    "Could not save the environments",
                )
                .description(error.to_string()),
                cx,
            );
        }
    }

    /// (Re)subscribes to a machine's shell: a fresh snapshot replaces its held rows.
    fn subscribe_shell(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        let Some(link) = self.links.get_mut(&key) else {
            return;
        };
        link.shell = None;
        let Ok(shell) = link.client.subscribe_shell() else {
            return;
        };
        self.shell.resubscribed(key);
        let (pump, mut batches) = bridge::pump(shell);
        let task = cx.spawn(async move |this, cx| {
            while let Some(batch) = batches.recv().await {
                let applied = this.update(cx, |this, cx| this.apply_shell(key, batch, cx));
                if applied.is_err() {
                    break;
                }
            }
        });
        link.shell = Some((pump, task));
    }

    fn apply_shell(
        &mut self,
        key: ServerKey,
        batch: Batch<ShellStreamItem>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        let mut resync = false;
        for event in batch {
            match event {
                Ok(StreamEvent::Item(item)) => match self.shell.apply(key, item) {
                    Ok(applied) => changed |= applied,
                    Err(NeedsResync) => {
                        resync = true;
                        break;
                    }
                },
                Ok(StreamEvent::Resubscribed) => self.shell.resubscribed(key),
                // An item we can't read leaves the rows behind the server: start over from a
                // snapshot, like the TS client.
                Err(CallError::Decode(_)) => {
                    resync = true;
                    break;
                }
                Err(error) => self.report(Some(error.to_string().into()), cx),
            }
        }
        if resync {
            self.subscribe_shell(key, cx);
        }
        if changed {
            self.shell_version += 1;
            self.keep_soon(key, cx);
            self.load_favicons(cx);
            self.open_first_draft(cx);
            self.finish_side_chat(cx);
            if let Selection::Thread(id) = &self.selection
                && let Some(there) = self.moved_to(id)
            {
                self.open_in_main_view(there, cx);
            }
            self.visit_open_thread(cx);
            cx.notify();
        }
    }

    /// `ThreadHandoffFollower`: where a thread that moved to another machine continues, once this
    /// app is connected there.
    pub(super) fn moved_to(&self, id: &ThreadId) -> Option<ThreadId> {
        let handoff = self.shell.threads.get(id)?.extra.get("handoff")?;
        if handoff["state"] != "departed" {
            return None;
        }
        let there = ThreadId::from(handoff["threadId"].as_str()?.to_owned());
        let machine = self.machine_by_id(handoff["environmentId"].as_str()?)?;
        (machine.is_connected() && self.shell.threads.contains_key(&there)).then_some(there)
    }

    /// Whether a machine may still send its first list of threads.
    pub fn is_loading(&self) -> bool {
        self.machines.iter().any(|machine| {
            machine.saved.enabled
                && !self.shell.is_synchronized(machine.key)
                && matches!(
                    machine.status,
                    ConnectionStatus::Connecting | ConnectionStatus::Connected { .. }
                )
        })
    }

    /// Like the web app's root route: with nothing open, a new thread in the latest project. It
    /// waits for the machines still making their first attempt, so the pick does not depend on
    /// which of them answers first.
    pub(super) fn open_first_draft(&mut self, cx: &mut Context<Self>) {
        if self.selection != Selection::None || self.host.is_some() || self.is_loading() {
            return;
        }
        // `sortScopedProjectsForSidebar` by "updated_at": the last message, or an unused
        // project's own time.
        let time = |stamp: &str| crate::time::parse_iso_ms(stamp).unwrap_or(i64::MIN);
        let mut used: HashMap<&ProjectId, i64> = HashMap::new();
        for thread in self.shell.threads.values() {
            if self.shell.family.is_listed(thread) && thread.archived_at.is_none() {
                let sent = thread.extra.get("latestUserMessageAt");
                let at = time(sent.and_then(Value::as_str).unwrap_or(&thread.updated_at));
                let latest = used.entry(&thread.project_id).or_insert(at);
                *latest = at.max(*latest);
            }
        }
        let projects = self.shell.projects.iter();
        let latest = projects
            .filter(|project| !crate::project_groups::has_stamp(project, "archivedAt"))
            .max_by_key(|project| {
                let used = used.get(&project.id).copied();
                used.unwrap_or_else(|| time(&project.updated_at))
            })
            .map(|project| project.id.clone());
        if let Some(project) = latest {
            self.start_draft(project, cx);
        }
    }

    /// Reads from the machine of what is open. Called whenever the selection changes.
    pub(super) fn follow_selection(&mut self) {
        let key = match &self.selection {
            Selection::Thread(id) => self.server_of_thread(id),
            Selection::Draft { project, .. } => self.server_of_project(project),
            Selection::None => None,
        };
        if let Some(key) = key {
            self.set_current(key);
        }
    }

    pub(super) fn set_current(&mut self, key: ServerKey) {
        if key != self.current {
            self.current = key;
            self.config_version += 1;
        }
    }

    /// The machines a project can be added on, pinned ones first, then this computer
    /// (`addProjectEnvironmentOptions`).
    pub fn connected_machines(&self) -> Vec<&Machine> {
        let primary = self.primary().key;
        let mut machines = self.listed_machines();
        machines.retain(|machine| machine.is_connected());
        machines.sort_by_cached_key(|machine| {
            let label = machine.saved.label.to_lowercase();
            (!machine.saved.pinned, machine.key != primary, label)
        });
        machines
    }

    fn server_of_thread(&self, id: &ThreadId) -> Option<ServerKey> {
        self.shell.threads.get(id).map(|thread| thread.server)
    }

    fn server_of_project(&self, id: &ProjectId) -> Option<ServerKey> {
        let mut projects = self.shell.projects.iter();
        projects
            .find(|project| project.id == *id)
            .map(|project| project.server)
    }

    /// Tries a machine again now, switching it on if it is off.
    pub fn retry(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        if !self.machine(key).saved.enabled {
            self.set_machine_enabled(key, true, cx);
        } else if let Some(link) = self.links.get(&key) {
            link.client.retry();
        }
    }

    /// The window came to the front: machines waiting out a long backoff are tried at once.
    pub fn retry_waiting(&self) {
        for (key, link) in &self.links {
            if matches!(
                self.machine(*key).status,
                ConnectionStatus::Reconnecting {
                    retry_at: Some(_),
                    ..
                }
            ) {
                link.client.retry();
            }
        }
    }

    pub fn set_machine_enabled(&mut self, key: ServerKey, enabled: bool, cx: &mut Context<Self>) {
        if self.machine(key).saved.enabled == enabled {
            return;
        }
        self.machine_mut(key).saved.enabled = enabled;
        self.save_machines(cx);
        if enabled {
            self.link(key, cx);
        } else {
            self.unlink(key, cx);
        }
    }

    /// Changes what is saved about a machine besides its connection.
    pub fn edit_machine(
        &mut self,
        key: ServerKey,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut SavedEnvironment),
    ) {
        edit(&mut self.machine_mut(key).saved);
        self.routes_changed(key);
        self.config_version += 1;
        self.save_machines(cx);
        cx.notify();
    }

    /// Forgets a machine: its credentials, its rows and the drafts for its projects.
    pub fn remove_machine(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        let threads = self.shell.threads.values();
        let threads: HashSet<ThreadId> = threads
            .filter(|thread| thread.server == key)
            .map(|thread| thread.id.clone())
            .collect();
        let projects = self.shell.projects.iter();
        let projects: HashSet<ProjectId> = projects
            .filter(|project| project.server == key)
            .map(|project| project.id.clone())
            .collect();
        if self.current == key {
            self.thread.update(cx, |thread, _| thread.kept_at = None);
        }
        self.unlink(key, cx);
        if let Some(id) = self.machine(key).environment_id() {
            super::cache::forget(id);
        }
        // After the composer has put away what it was showing.
        cx.defer(move |cx| crate::composer::SavedDrafts::forget(&threads, &projects, cx));
        self.machines.retain(|machine| machine.key != key);
        self.current = match &self.selection {
            Selection::None => self.primary().key,
            _ => self.current,
        };
        self.save_machines(cx);
        cx.notify();
    }

    /// Saves a pairing: a new machine, or a new or renewed address of a known one.
    pub fn save_pairing(&mut self, paired: environments::Paired, cx: &mut Context<Self>) {
        let known = self
            .machines
            .iter()
            .find(|machine| machine.saved.matches(&paired))
            .map(|machine| machine.key);
        match known {
            Some(key) => {
                self.edit_machine(key, cx, |saved| saved.upsert(paired));
                self.set_machine_enabled(key, true, cx);
                // The renewed token may be for the address that refused the old one.
                self.retry(key, cx);
            }
            None => {
                let key = self.add_machine(paired.into(), cx);
                if self.machines.len() == 1 {
                    self.current = key;
                }
                self.save_machines(cx);
            }
        }
        self.pairing = Pairing::default();
        cx.notify();
    }

    /// The shell a view of only this session's machine shows.
    pub(super) fn shell_of(&self, key: ServerKey) -> ShellState {
        self.shell.of_server(key)
    }
}

/// `resolveProjectProviderInstanceEnabled`.
fn is_on(settings: &Value, provider: &ServerProvider, project: Option<&ProjectId>) -> bool {
    if settings.is_null() {
        return provider.enabled;
    }
    let id = provider.instance_id.as_str();
    let instance = &settings["providerInstances"][id];
    if instance["driver"] == "grok" {
        return false;
    }
    let own = project.and_then(|project| {
        settings["projectSettingsOverrides"][project]["providerInstances"][id]["enabled"].as_bool()
    });
    own.unwrap_or_else(|| {
        if instance.is_null() {
            matches!(id, "codex" | "claudeAgent")
        } else {
            crate::settings::pages::providers::instance_enabled(instance)
        }
    })
}

/// The first driver's instances go before any other's, and each driver's default instance first.
fn automatic_model(
    providers: &[ServerProvider],
    on: impl Fn(&ServerProvider) -> bool,
) -> Option<ModelSelection> {
    let selectable = |provider: &ServerProvider| {
        on(provider) && provider.availability.as_deref() != Some("unavailable")
    };
    let healthy = |provider: &ServerProvider| {
        let backends = provider.extra.get("subProviders").and_then(Value::as_array);
        selectable(provider)
            && match provider.status {
                ProviderStatus::Ready => true,
                ProviderStatus::Warning => backends.into_iter().flatten().any(|backend| {
                    backend["unavailableReason"].is_null()
                        && provider
                            .models
                            .iter()
                            .any(|model| model.extra.get("subProvider") == backend.get("name"))
                }),
                ProviderStatus::Error | ProviderStatus::Disabled => false,
            }
    };
    let first = &providers.first()?.driver;
    let mut order: Vec<&ServerProvider> = providers.iter().collect();
    let place = |provider: &ServerProvider| {
        let group = providers
            .iter()
            .position(|other| other.driver == provider.driver);
        (group, provider.instance_id.as_str() != provider.driver)
    };
    order.sort_by_key(|provider| place(provider));
    let pick = |among: &[&ServerProvider]| -> Option<ModelSelection> {
        let provider = among
            .iter()
            .find(|provider| healthy(provider))
            .or_else(|| {
                among.iter().find(|provider| {
                    selectable(provider) && provider.status != ProviderStatus::Error
                })
            })?;
        let models = &provider.models;
        let model = models
            .iter()
            .find(|model| model.is_default == Some(true) && !model.is_custom)
            .or_else(|| models.iter().find(|model| !model.is_custom))
            .or(models.first())?;
        Some(ModelSelection::new(&provider.instance_id, &model.slug))
    };
    let group: Vec<_> = order
        .iter()
        .copied()
        .filter(|provider| provider.driver == *first)
        .collect();
    pick(&group).or_else(|| pick(&order))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn provider(id: &str, driver: &str, models: &[&str]) -> ServerProvider {
        let models: Vec<_> = (models.iter())
            .map(
                |slug| json!({"slug": slug, "name": slug, "isCustom": false, "capabilities": null}),
            )
            .collect();
        serde_json::from_value(json!({
            "instanceId": id, "driver": driver, "enabled": true, "installed": true,
            "version": null, "status": "ready", "auth": {"status": "unknown"},
            "checkedAt": "2026-12-24T00:00:00.000Z", "models": models,
        }))
        .unwrap()
    }

    #[test]
    fn the_automatic_model_skips_providers_the_settings_turned_off() {
        let providers = [
            provider("codex", "codex", &["gpt"]),
            provider("work", "claudeAgent", &["opus"]),
            provider("claudeAgent", "claudeAgent", &["sonnet"]),
        ];
        let settings = json!({
            "providerInstances": {
                "codex": {"driver": "codex", "enabled": false},
                "work": {"driver": "claudeAgent"},
            },
            "projectSettingsOverrides": {
                "own": {"providerInstances": {"codex": {"enabled": true}}},
            },
        });
        let pick = |project: Option<&ProjectId>| {
            automatic_model(&providers, |provider| is_on(&settings, provider, project))
                .map(|model| model.model)
        };
        assert_eq!(pick(None).as_deref(), Some("sonnet"));
        assert_eq!(pick(Some(&"own".to_owned())).as_deref(), Some("gpt"));
    }
}
