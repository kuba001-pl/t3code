//! What an OpenCode 2 server announces after it was read (`makeOpenCode2CatalogWatch` and the
//! driver's `followScans`). A server lists its models before discovery ends and only
//! `model.updated` says when it did, and a location's commands and skills are complete once
//! `command.updated` and `skill.updated` came. One event stream per server follows both and borrows
//! nothing, so an idle server still stops.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};

use super::lock;
use super::opencode_server::{Conn, HttpError, location};
use super::status_opencode::{
    CatalogModel, fingerprint, is_v2, provider_models, read_named_catalog, read_settled,
};

/// Folders whose models are watched (`WATCHED_DIRECTORIES`).
const WATCHED: usize = 16;
/// OpenCode announces one change as a burst of events.
const BURST: Duration = Duration::from_millis(250);
const REREAD_TIMEOUT: Duration = Duration::from_secs(30);
const SCAN_WAIT: Duration = Duration::from_secs(10);

/// What the provider list has to act on.
pub(super) enum Notice {
    /// A server was started or connected to; a session reads no catalog when it does that.
    Connected(String, Arc<Conn>),
    /// The instance's machine models changed.
    Catalog(String),
    /// An instance's folder is to be scanned again.
    Rescan(String, String),
}

struct Watched {
    /// The folder a scan asked for; `None` for the machine.
    folder: Option<String>,
    /// Where the server reads it; its own default without one.
    directory: Option<String>,
    fingerprint: Option<String>,
}

struct Following {
    url: String,
    /// Whether the server gave its events, once it answered.
    subscribed: watch::Sender<Option<bool>>,
    /// Asks for the watched catalogs to be read again.
    reads: Notify,
    /// The machine first, then the folders from the oldest on.
    watched: Mutex<Vec<Watched>>,
}

#[derive(Default)]
struct Instance {
    following: Option<Arc<Following>>,
    task: Option<tokio::task::AbortHandle>,
    /// The newest machine catalog the watch read; `None` when the last check knows better.
    catalog: Option<Vec<CatalogModel>>,
    /// The last machine catalog a check read (`lastLoaded`).
    loaded: Vec<CatalogModel>,
    /// The server whose scans `scanned` holds; a scan is announced only once.
    scanned_on: String,
    scanned: watch::Sender<HashSet<String>>,
    /// Skills announced after a location's scan, such as a new SKILL.md.
    skill_updates: HashMap<String, u64>,
    /// Locations T3 has listed, with the folder they were asked for as.
    listed: HashMap<String, String>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[derive(Default)]
struct State {
    instances: HashMap<String, Instance>,
    notices: Option<mpsc::UnboundedSender<Notice>>,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    lock(STATE.get_or_init(Mutex::default))
}

/// The notices from now on.
pub(super) fn notices() -> mpsc::UnboundedReceiver<Notice> {
    let (sender, receiver) = mpsc::unbounded_channel();
    state().notices = Some(sender);
    receiver
}

impl State {
    fn notify(&self, notice: Notice) {
        if let Some(notices) = &self.notices {
            let _ = notices.send(notice);
        }
    }
}

/// `openCode2Server.connections`.
pub(super) fn connected(instance_id: &str, conn: &Arc<Conn>) {
    state().notify(Notice::Connected(instance_id.to_owned(), conn.clone()));
}

/// A rebuilt instance knows nothing of its servers.
pub(super) fn forget(instance_id: &str) {
    let gone = state().instances.remove(instance_id);
    drop(gone);
}

fn follow(instance_id: &str, conn: &Arc<Conn>) -> Arc<Following> {
    let mut state = state();
    let instance = state.instances.entry(instance_id.to_owned()).or_default();
    if let Some(following) = &instance.following
        && following.url == conn.url
    {
        return following.clone();
    }
    // Subscribing again to the same server keeps the scans it already announced.
    if instance.scanned_on != conn.url {
        instance.scanned_on.clone_from(&conn.url);
        instance.scanned.send_replace(HashSet::new());
    }
    let following = Arc::new(Following {
        url: conn.url.clone(),
        subscribed: watch::Sender::new(None),
        reads: Notify::new(),
        watched: Mutex::default(),
    });
    instance.following = Some(following.clone());
    let task = tokio::spawn(run(instance_id.to_owned(), conn.clone(), following.clone()));
    if let Some(old) = instance.task.replace(task.abort_handle()) {
        old.abort();
    }
    following
}

/// Follows the machine's catalog beside a read of it.
pub(super) fn follow_machine(instance_id: &str, conn: &Arc<Conn>, directory: Option<&str>) {
    let following = follow(instance_id, conn);
    let mut watched = lock(&following.watched);
    if !watched.iter().any(|one| one.folder.is_none()) {
        let machine = Watched {
            folder: None,
            directory: directory.map(str::to_owned),
            fingerprint: None,
        };
        watched.insert(0, machine);
    }
    following.reads.notify_one();
}

/// Follows a folder's catalog beside a read of it that settled on `settled`.
pub(super) fn follow_folder(
    instance_id: &str,
    conn: &Arc<Conn>,
    folder: &str,
    settled: Option<&[CatalogModel]>,
) {
    let following = follow(instance_id, conn);
    let mut watched = lock(&following.watched);
    let known = watched
        .iter()
        .position(|one| one.folder.as_deref() == Some(folder))
        .and_then(|at| watched.remove(at).fingerprint);
    watched.push(Watched {
        folder: Some(folder.to_owned()),
        directory: Some(folder.to_owned()),
        fingerprint: settled.and_then(fingerprint).or(known),
    });
    let folders = watched.iter().filter(|one| one.folder.is_some()).count();
    if folders > WATCHED
        && let Some(oldest) = watched.iter().position(|one| one.folder.is_some())
    {
        watched.remove(oldest);
    }
    following.reads.notify_one();
}

/// Whether the server's events are followed.
async fn subscribed(following: &Following) -> bool {
    let mut subscribed = following.subscribed.subscribe();
    subscribed
        .wait_for(Option::is_some)
        .await
        .is_ok_and(|answer| *answer == Some(true))
}

async fn run(instance_id: String, conn: Arc<Conn>, following: Arc<Following>) {
    let events = conn.subscribe().await.ok();
    following.subscribed.send_replace(Some(events.is_some()));
    if let Some(events) = events {
        tokio::select! {
            () = note_events(&instance_id, &following, events) => {}
            () = follow_catalogs(&instance_id, &conn, &following) => {}
        }
    } else {
        // Unwatched, a catalog kept from an earlier server would override every later check.
        let mut state = state();
        if let Some(instance) = state.instances.get_mut(&instance_id)
            && instance.catalog.take().is_some()
        {
            state.notify(Notice::Catalog(instance_id.clone()));
        }
    }
    if let Some(instance) = state().instances.get_mut(&instance_id)
        && instance
            .following
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &following))
    {
        instance.following = None;
    }
}

/// Reads the server's events until they end.
async fn note_events(
    instance_id: &str,
    following: &Following,
    mut events: mpsc::UnboundedReceiver<Value>,
) {
    // The half of a scan's end each location already announced.
    let mut halves: HashMap<String, String> = HashMap::new();
    while let Some(event) = events.recv().await {
        let kind = event["type"].as_str().unwrap_or_default();
        if kind == "model.updated" {
            following.reads.notify_one();
        }
        if kind != "command.updated" && kind != "skill.updated" {
            continue;
        }
        let Some(directory) = event["location"]["directory"].as_str() else {
            continue;
        };
        if kind == "skill.updated" {
            note_skills(instance_id, directory);
        }
        match halves.get(directory) {
            Some(half) if half != kind => {
                halves.remove(directory);
                if let Some(instance) = state().instances.get(instance_id) {
                    instance
                        .scanned
                        .send_if_modified(|scanned| scanned.insert(directory.to_owned()));
                }
            }
            Some(_) => {}
            None => {
                halves.insert(directory.to_owned(), kind.to_owned());
            }
        }
    }
}

/// The `skill.updated` that ends a scan is covered by the read that waits for that scan.
fn note_skills(instance_id: &str, directory: &str) {
    let mut state = state();
    let Some(instance) = state.instances.get_mut(instance_id) else {
        return;
    };
    let listed = instance.listed.get(directory).cloned();
    if listed.is_none() && !instance.scanned.borrow().contains(directory) {
        return;
    }
    *instance
        .skill_updates
        .entry(directory.to_owned())
        .or_default() += 1;
    if let Some(folder) = listed {
        state.notify(Notice::Rescan(instance_id.to_owned(), folder));
    }
}

async fn follow_catalogs(instance_id: &str, conn: &Conn, following: &Following) {
    // A new server lists its startup snapshot first; nothing else reads it unless a check did.
    let machine = lock(&following.watched)
        .iter()
        .find(|one| one.folder.is_none())
        .map(|one| one.directory.clone());
    if let Some(directory) = machine {
        reread(instance_id, conn, following, (None, directory), true).await;
    }
    loop {
        following.reads.notified().await;
        while tokio::time::timeout(BURST, following.reads.notified())
            .await
            .is_ok()
        {}
        let catalogs: Vec<_> = lock(&following.watched)
            .iter()
            .map(|one| (one.folder.clone(), one.directory.clone()))
            .collect();
        for four in catalogs.chunks(4) {
            let reads = four
                .iter()
                .map(|catalog| reread(instance_id, conn, following, catalog.clone(), false));
            futures_util::future::join_all(reads).await;
        }
    }
}

/// Reads a watched catalog again and reports it when it changed.
async fn reread(
    instance_id: &str,
    conn: &Conn,
    following: &Following,
    (folder, directory): (Option<String>, Option<String>),
    settle: bool,
) {
    let directory = directory.as_deref();
    let read = async {
        if settle {
            return read_settled(conn, directory).await;
        }
        for _ in 0..3 {
            if let Ok(models) = read_named_catalog(conn, directory).await {
                return Some(models);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        read_named_catalog(conn, directory).await.ok()
    };
    // Nothing else bounds this read, and one that hangs would hold every later change.
    let Ok(Some(models)) = tokio::time::timeout(REREAD_TIMEOUT, read).await else {
        return;
    };
    let Some(print) = fingerprint(&models) else {
        return;
    };
    {
        let mut watched = lock(&following.watched);
        let Some(watched) = watched.iter_mut().find(|one| one.folder == folder) else {
            return;
        };
        if watched.fingerprint.as_deref() == Some(print.as_str()) {
            return;
        }
        watched.fingerprint = Some(print);
    }
    let mut state = state();
    match folder {
        Some(folder) => state.notify(Notice::Rescan(instance_id.to_owned(), folder)),
        None => {
            if let Some(instance) = state.instances.get_mut(instance_id) {
                instance.catalog = Some(models);
                state.notify(Notice::Catalog(instance_id.to_owned()));
            }
        }
    }
}

/// The catalog the last machine check read, for one that could not finish.
pub(super) fn last_loaded(instance_id: &str) -> Vec<CatalogModel> {
    let state = state();
    let instance = state.instances.get(instance_id);
    instance.map_or_else(Vec::new, |instance| instance.loaded.clone())
}

pub(super) fn keep_loaded(instance_id: &str, models: &[CatalogModel]) {
    let mut state = state();
    let instance = state.instances.entry(instance_id.to_owned()).or_default();
    instance.loaded = models.to_vec();
}

/// `withOpenCode2Catalog`: a catalog read after the check reports the health the check would have.
/// `None` when the watch knows nothing newer than `snapshot`.
pub(super) fn over(instance_id: &str, config: &Value, snapshot: &Value) -> Option<Value> {
    let state = state();
    let catalog = state.instances.get(instance_id)?.catalog.as_ref()?;
    let version = snapshot["version"]
        .as_str()
        .filter(|version| is_v2(version))?;
    if snapshot["status"] == "error" || snapshot["status"] == "disabled" {
        return None;
    }
    let mut next = snapshot.clone();
    next["status"] = json!("ready");
    next["auth"]["status"] = json!("authenticated");
    next["message"] = json!(ready_message(version, catalog.len()));
    next["models"] = json!(provider_models(config, catalog));
    Some(next)
}

pub(super) fn ready_message(version: &str, count: usize) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("OpenCode {version} lists {count} model{plural}.")
}

/// A folder's skills and commands (`listOpenCode2Workspace`). Until its scan ends a location lists
/// only built-ins, and nothing but the scan's end tells the two apart: unless that was seen, the
/// first read starts the scan and a second one lists what it found.
pub(super) async fn list_workspace(
    instance_id: &str,
    conn: &Arc<Conn>,
    folder: &str,
) -> Result<(Value, Value), HttpError> {
    let following = follow(instance_id, conn);
    let follows = subscribed(&following).await;
    let directory = super::cursor_adapter::normalize_path(folder);
    let (scans, was_listed) = {
        let mut state = state();
        let instance = state.instances.entry(instance_id.to_owned()).or_default();
        (
            instance.scanned.clone(),
            instance.listed.contains_key(&directory),
        )
    };
    let updates = || {
        let state = state();
        let instance = state.instances.get(instance_id);
        instance.and_then(|instance| instance.skill_updates.get(&directory).copied())
    };
    let query = location(&directory);
    let read = || async {
        let (skills, commands) = tokio::try_join!(
            conn.get("/api/skill", &query),
            conn.get("/api/command", &query)
        )?;
        Ok((skills["data"].clone(), commands["data"].clone()))
    };
    // Without events no scan can be awaited, so the first read has to do.
    let saw_scan = !follows || scans.borrow().contains(&directory);
    let mut before = updates();
    let mut lists = read().await?;
    if !saw_scan {
        let mut ended = scans.subscribe();
        let wait = conn.probe_timeout(SCAN_WAIT);
        let _ =
            tokio::time::timeout(wait, ended.wait_for(|ended| ended.contains(&directory))).await;
        before = updates();
        lists = read().await?;
    }
    // A location loaded before T3 watched never announces its scan; it is waited for only once.
    scans.send_if_modified(|scanned| scanned.insert(directory.clone()));
    let missed = !was_listed && updates() != before;
    let mut state = state();
    let instance = state.instances.entry(instance_id.to_owned()).or_default();
    instance.listed.insert(directory, folder.to_owned());
    // The events rescan a listed location; a first read may miss what they announced.
    if missed {
        state.notify(Notice::Rescan(instance_id.to_owned(), folder.to_owned()));
    }
    Ok(lists)
}
