//! The browser this server runs for agents (`apps/server/src/preview/ServerBrowser*.ts`).

pub mod actions;
pub mod broker;
pub mod capture;
pub mod contexts;
pub mod control;
pub mod failure;
pub mod files;
pub mod host_check;
pub mod install;
mod operations;
mod pdf;
pub mod recording;
mod refs;
mod scripts;
mod snapshot;
pub mod stream;
pub mod tab;
pub mod text;
pub mod viewer;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use futures_util::future::join_all;
use indexmap::IndexMap;
use serde_json::{Value, json};

use self::contexts::{Contexts, Options};
use self::control::{Turn, start};
use self::failure::{Failure, Result, interrupted};
use self::install::Installer;
use self::tab::{Adopted, CLOSE_GRACE, Tab};
use self::viewer::{Viewer, Watch};
use crate::browser::FilePayload;
use crate::host::preview::{Previews, Profiles};

pub use self::contexts::RENDER_SCALE;
pub use self::operations::Request;

const AGENT_TABS: usize = 8;
const SERVER_TABS: usize = 32;
const AGENT_TAB_IDLE: Duration = Duration::from_secs(30 * 60);
const IDLE_SWEEP: Duration = Duration::from_secs(60);
const IDLE_BROWSER: Duration = Duration::from_secs(5 * 60);

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A tab by its thread and its own id.
pub type Key = (String, String);

pub fn key_of(tab: &Value) -> Key {
    let part = |key: &str| tab[key].as_str().unwrap_or_default().to_owned();
    (part("threadId"), part("tabId"))
}

type Opening = Turn<Result<Arc<Tab>>>;

struct Pending {
    agent: Option<String>,
    opening: Option<Opening>,
}

#[derive(Default)]
struct Tables {
    tabs: IndexMap<Key, Arc<Tab>>,
    /// Tabs on their way, which count towards the limits.
    pending: HashMap<Key, Pending>,
    /// Pending tabs that were closed before they opened.
    closed_pending: HashSet<Key>,
    adopted: HashMap<Key, Adopted>,
    /// Tabs whose session just closed, so nobody is told to come back.
    closed_sessions: HashSet<Key>,
    /// Idle tabs that are giving up their slot.
    reclaiming: HashSet<Key>,
}

impl Tables {
    fn reservations(&self) -> impl Iterator<Item = &Pending> {
        self.pending
            .iter()
            .filter(|(key, _)| !self.tabs.contains_key(*key))
            .map(|(_, pending)| pending)
    }

    fn is_full(&self) -> bool {
        self.tabs.len() + self.reservations().count() >= SERVER_TABS
    }

    fn is_full_for(&self, agent: &str) -> bool {
        let open = self
            .tabs
            .values()
            .filter(|tab| tab.control.agent_id() == Some(agent))
            .count();
        let opening = self
            .reservations()
            .filter(|pending| pending.agent.as_deref() == Some(agent))
            .count();
        open + opening >= AGENT_TABS
    }

    /// Agents' tabs nobody watches or has used for long.
    fn idle(&self) -> impl Iterator<Item = &Arc<Tab>> {
        self.tabs.iter().filter_map(|(key, tab)| {
            let idle = tab.control.agent_id().is_some()
                && !self.reclaiming.contains(key)
                && !tab.is_visible()
                && tab.state().used.elapsed() > AGENT_TAB_IDLE;
            idle.then_some(tab)
        })
    }
}

pub struct ServerBrowser {
    previews: Arc<Previews>,
    profiles: Arc<Profiles>,
    pub contexts: Arc<Contexts>,
    pub installer: Arc<Installer>,
    base_dir: PathBuf,
    downloads: PathBuf,
    attachments: PathBuf,
    tables: Mutex<Tables>,
    pub broker: broker::Broker,
}

impl ServerBrowser {
    pub fn new(
        config: &crate::config::ServerConfig,
        previews: Arc<Previews>,
        profiles: Arc<Profiles>,
    ) -> Arc<Self> {
        let folder = config.state_dir.join("server-browser");
        let installer = Installer::new(&config.base_dir);
        let base_dir = config.base_dir.clone();
        let (own_installer, own_base_dir) = (installer.clone(), base_dir.clone());
        Arc::new_cyclic(|server: &std::sync::Weak<Self>| {
            let server = server.clone();
            Self {
                previews,
                profiles,
                installer: own_installer,
                base_dir: own_base_dir,
                contexts: Contexts::new(Options {
                    profiles: folder.join("profiles"),
                    executable: Box::new(move || {
                        let installer = installer.clone();
                        async move { installer.executable().await }.boxed()
                    }),
                    diagnose: Box::new(move |executable, error| {
                        let command = host_check::setup_command(Some(&base_dir));
                        async move { host_check::diagnose(&executable, error, command).await }
                            .boxed()
                    }),
                    idle: IDLE_BROWSER,
                    closed: Box::new(move |context| {
                        let Some(server) = server.upgrade() else {
                            return;
                        };
                        for tab in server.tabs() {
                            if Arc::ptr_eq(tab.page.context(), context) {
                                tab.drop_from(true, false);
                            }
                        }
                    }),
                }),
                downloads: folder.join("downloads"),
                attachments: config.attachments_dir(),
                tables: Mutex::default(),
                broker: broker::Broker::default(),
            }
        })
    }

    /// Follows what clients do to the tabs, from the very first one.
    pub fn start(self: &Arc<Self>, base_dir: &Path) {
        let mut events = self.previews.events();
        let server = self.clone();
        tokio::spawn(async move {
            // Downloads belong to tabs, and none outlives the server.
            let _ = tokio::fs::remove_dir_all(&server.downloads).await;
            while let Some(event) = events.recv().await {
                server.mirror(&event).await;
            }
        });
        let server = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(server) = server.upgrade() {
                server.close_idle();
                drop(server);
                tokio::time::sleep(IDLE_SWEEP).await;
            }
        });
        if !contexts::sandbox_disabled() && host_check::sandbox_blocked() {
            eprintln!(
                "This host blocks the sandbox T3's browser runs in, so browser tabs and HTML \
                 previews will not start. Run `{}` once to allow it.",
                host_check::setup_command(Some(base_dir))
            );
        }
    }

    /// Why a browser did not stay up, when the host is to blame.
    pub async fn diagnose(&self, executable: &Path, error: crate::browser::Error) -> Failure {
        let command = host_check::setup_command(Some(&self.base_dir));
        host_check::diagnose(executable, error, command).await
    }

    /// Ends every browser process.
    pub async fn stop(&self) {
        self.contexts.close().await;
    }

    fn tabs(&self) -> Vec<Arc<Tab>> {
        lock(&self.tables).tabs.values().cloned().collect()
    }

    fn tab(&self, key: &Key) -> Option<Arc<Tab>> {
        lock(&self.tables).tabs.get(key).cloned()
    }

    fn has(&self, tab: &Arc<Tab>) -> bool {
        self.tab(&tab.key())
            .is_some_and(|known| Arc::ptr_eq(&known, tab))
    }

    /// Lists an opened tab, unless it was closed meanwhile.
    fn publish(&self, tab: &Arc<Tab>) -> bool {
        let key = tab.key();
        let mut tables = lock(&self.tables);
        if tables.closed_pending.contains(&key) {
            return false;
        }
        tables.tabs.insert(key, tab.clone());
        true
    }

    fn forget(&self, tab: &Arc<Tab>) -> bool {
        let key = tab.key();
        let mut tables = lock(&self.tables);
        let known = tables
            .tabs
            .get(&key)
            .is_some_and(|known| Arc::ptr_eq(known, tab));
        if known {
            tables.tabs.shift_remove(&key);
        }
        known
    }

    fn is_session_closed(&self, tab: &Tab) -> bool {
        lock(&self.tables).closed_sessions.contains(&tab.key())
    }

    async fn create_tab(
        self: &Arc<Self>,
        snapshot: &Value,
        crashed_url: Option<String>,
    ) -> Result<Arc<Tab>> {
        let mut opened = Vec::new();
        let created = Tab::open(self, snapshot, &mut opened, crashed_url).await;
        if created.is_err() {
            // An unlisted tab is known to nobody, so nothing else would ever close it.
            for opened in opened.into_iter().rev() {
                opened.close().await;
            }
        }
        created
    }

    /// Reserves `key` while `work` opens its tab.
    fn begin(
        self: &Arc<Self>,
        tables: &mut Tables,
        key: Key,
        agent: Option<String>,
        work: impl Future<Output = Result<Arc<Tab>>> + Send + 'static,
    ) -> Opening {
        let (server, own) = (self.clone(), key.clone());
        let opening = start(
            async move {
                let opened = work.await;
                let mut tables = lock(&server.tables);
                tables.pending.remove(&own);
                tables.closed_pending.remove(&own);
                drop(tables);
                opened
            },
            Err(Failure::TabNotFound),
        );
        let pending = Pending {
            agent,
            opening: Some(opening.clone()),
        };
        tables.pending.insert(key, pending);
        opening
    }

    fn reopen(
        self: &Arc<Self>,
        tab: &Arc<Tab>,
        work: impl Future<Output = Result<Arc<Tab>>> + Send + 'static,
    ) {
        let agent = tab.control.agent_id().map(str::to_owned);
        drop(self.begin(&mut lock(&self.tables), tab.key(), agent, work));
    }

    fn ensure_tab(self: &Arc<Self>, snapshot: &Value) -> Opening {
        let key = key_of(snapshot);
        let mut tables = lock(&self.tables);
        let opening = tables
            .pending
            .get(&key)
            .and_then(|pending| pending.opening.clone());
        if let Some(opening) = opening {
            return opening;
        }
        if let Some(tab) = tables.tabs.get(&key) {
            return std::future::ready(Ok(tab.clone())).boxed().shared();
        }
        let agent = snapshot["automationOwner"].as_str().map(str::to_owned);
        let (server, snapshot) = (self.clone(), snapshot.clone());
        self.begin(&mut tables, key, agent, async move {
            let created = server.create_tab(&snapshot, None).await;
            if let Err(error) = &created {
                let cause = match error {
                    Failure::HostSetup { .. } => String::new(),
                    _ => "server preview tab failed to start: ".to_owned(),
                };
                eprintln!("{cause}{}", error.message());
            }
            created
        })
    }

    pub async fn find_tab(self: &Arc<Self>, thread: &str, tab: &str) -> Result<Arc<Tab>> {
        if let Some(tab) = self.tab(&(thread.to_owned(), tab.to_owned())) {
            return Ok(tab);
        }
        let snapshot = self
            .previews
            .find(&json!({"threadId": thread, "tabId": tab}))
            .filter(|snapshot| snapshot["runtime"] == "server")
            .ok_or(Failure::TabNotFound)?;
        self.ensure_tab(&snapshot)
            .await
            .map_err(|error| match error {
                Failure::TabNotFound => error,
                error => Failure::Launch(Box::new(error)),
            })
    }

    /// Reserves a place among the open tabs. Idle tabs give up theirs, longest idle first, only
    /// when an agent needs one and has room for it.
    async fn reserve(&self, agent: Option<&str>, reclaim: bool) -> Result<Key> {
        let key = (String::new(), uuid::Uuid::new_v4().to_string());
        loop {
            let idle = {
                let mut tables = lock(&self.tables);
                let full_for = agent.is_some_and(|agent| tables.is_full_for(agent));
                if agent.is_none() || !(full_for || tables.is_full()) {
                    let pending = Pending {
                        agent: agent.map(str::to_owned),
                        opening: None,
                    };
                    tables.pending.insert(key.clone(), pending);
                    return Ok(key);
                }
                let idle = tables
                    .idle()
                    .min_by_key(|tab| tab.state().used)
                    .filter(|_| reclaim && !full_for)
                    .cloned();
                tables.reclaiming.extend(idle.as_ref().map(|tab| tab.key()));
                idle
            };
            let Some(idle) = idle else {
                return Err(interrupted(
                    format!(
                        "Too many server browser tabs are open ({AGENT_TABS} per agent session, \
                         {SERVER_TABS} per server). Close one with t3_preview_close or reuse one \
                         from preview_status tabs."
                    ),
                    "tabLimit",
                ));
            };
            self.close_tabs(&idle.thread_id, Some(&idle.tab_id)).await;
            idle.drop_from(false, false);
            lock(&self.tables).reclaiming.remove(&idle.key());
        }
    }

    pub async fn open_tab(
        self: &Arc<Self>,
        input: Value,
        adopted: Option<Adopted>,
        reclaim: bool,
    ) -> Result<Arc<Tab>> {
        let agent = input["automationOwner"].as_str().map(str::to_owned);
        let reserved = self.reserve(agent.as_deref(), reclaim).await?;
        let snapshot = self.previews.open_with(&input, |snapshot| {
            let mut tables = lock(&self.tables);
            tables.pending.remove(&reserved);
            let key = key_of(snapshot);
            if let Some(adopted) = adopted {
                tables.adopted.insert(key.clone(), adopted);
            }
            let pending = Pending {
                agent,
                opening: None,
            };
            tables.pending.insert(key, pending);
        });
        let snapshot = snapshot.map_err(|error| {
            lock(&self.tables).pending.remove(&reserved);
            Failure::Other(error.message())
        })?;
        let opened = self.ensure_tab(&snapshot).await;
        if opened.is_err() {
            let (thread, tab) = key_of(&snapshot);
            self.close_tabs(&thread, Some(&tab)).await;
        }
        opened
    }

    fn close_idle(&self) {
        let idle: Vec<Arc<Tab>> = lock(&self.tables).idle().cloned().collect();
        for tab in idle {
            tab.drop_from(true, false);
        }
    }

    /// Closes a tab of the thread or all of them. Agents stop acting at once, and tabs that are
    /// still opening get a moment to notice.
    pub async fn close_tabs(&self, thread: &str, tab: Option<&str>) {
        let targets = self.previews.targets(thread, tab);
        let mut opening = Vec::new();
        for target in &targets {
            let key = (thread.to_owned(), target.clone());
            let open = {
                let mut tables = lock(&self.tables);
                let open = tables.tabs.get(&key).cloned();
                if open.is_none()
                    && let Some(pending) = tables.pending.get(&key)
                {
                    opening.extend(pending.opening.clone());
                    tables.closed_pending.insert(key);
                }
                open
            };
            if let Some(tab) = open {
                tab.control.close();
            }
        }
        let _ = tokio::time::timeout(CLOSE_GRACE, join_all(opening)).await;
        self.previews.close(thread, &targets);
    }

    async fn mirror(self: &Arc<Self>, event: &Value) {
        let key = key_of(event);
        let snapshot = &event["snapshot"];
        if event["type"] == "opened" {
            let ours = snapshot["runtime"] == "server" && {
                let tables = lock(&self.tables);
                snapshot.get("automationOwner").is_none()
                    || tables.pending.contains_key(&key)
                    || tables.tabs.contains_key(&key)
            };
            if ours {
                let _ = self.ensure_tab(snapshot).await;
            }
            return;
        }
        let Some(tab) = self.tab(&key) else {
            let mut tables = lock(&self.tables);
            if event["type"] == "closed" && tables.pending.contains_key(&key) {
                tables.closed_pending.insert(key);
            }
            return;
        };
        if event["type"] == "closed" {
            lock(&self.tables).closed_sessions.insert(key.clone());
            tab.drop_from(false, false);
            lock(&self.tables).closed_sessions.remove(&key);
        } else if event["type"] == "resized" {
            let (own, event) = (tab.clone(), event.clone());
            let applied = tab
                .control
                .system(async move { own.follow(&event).await })
                .await;
            if let Err(error) = applied {
                eprintln!(
                    "server preview could not apply a tab setting: {}",
                    error.message()
                );
            }
        }
    }

    /// The tab an agent means when it names none: its newest, or the one people look at.
    fn latest_tab(&self, thread: &str, agent: Option<&str>) -> Option<Arc<Tab>> {
        let mut tabs = self.tabs();
        tabs.retain(|tab| tab.thread_id == thread);
        let own = tabs
            .iter()
            .filter(|tab| agent.is_some() && tab.control.agent_id() == agent)
            .max_by_key(|tab| tab.created);
        own.or_else(|| {
            tabs.iter()
                .max_by_key(|tab| (tab.is_visible(), tab.state().used))
        })
        .cloned()
    }

    pub async fn attach_viewer(
        self: &Arc<Self>,
        thread: &str,
        tab: &str,
        watch: Watch,
    ) -> Result<Arc<Viewer>> {
        let tab = self.find_tab(thread, tab).await?;
        Viewer::attach(&tab, watch).await
    }

    /// Where a finished download lies, and the name to give it.
    pub fn download(&self, thread: &str, tab: &str, id: &str) -> Option<(PathBuf, String)> {
        let tab = self.tab(&(thread.to_owned(), tab.to_owned()))?;
        let state = tab.state();
        let saved = state.downloads.iter().find(|saved| saved.id == id)?;
        Some((saved.path.clone(), saved.name.clone()))
    }

    pub async fn answer_chooser(
        &self,
        thread: &str,
        tab: &str,
        chooser: &str,
        files: &[FilePayload],
    ) -> bool {
        match self.tab(&(thread.to_owned(), tab.to_owned())) {
            Some(tab) => tab.answer_chooser(chooser, files).await.unwrap_or(false),
            None => false,
        }
    }

    fn mark_used(&self, request: &Request) {
        for tab in self.tabs() {
            let own = request.agent.is_some() && tab.control.agent_id() == request.agent.as_deref();
            if tab.thread_id == request.thread
                && (own || request.tab.as_deref() == Some(&tab.tab_id))
            {
                tab.state().used = Instant::now();
            }
        }
    }
}
