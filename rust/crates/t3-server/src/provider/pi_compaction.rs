//! Pi's own compaction run on a copy of a session while its turn keeps working, handed to T3's
//! extension in the live Pi, which uses it the next time Pi compacts (`BackgroundCompactionService`
//! and `PiAdapter.prepareCompaction`). Behind the beta setting `backgroundCompactionEnabled`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::oneshot;

use super::pi::{PiSession, REQUEST_TIMEOUT, resolve};
use super::{Providers, lock, read_payload};
use crate::SharedState;
use crate::orchestration::engine::Published;
use crate::orchestration::sink::Event;
use crate::orchestration::str_field;
use crate::orchestration::switch::same_selection;

pub(super) const POINT_STATUS: &str = "t3-compaction-point";
const POINT_COMMAND: &str = "t3-compaction-point";
const PREPARED_COMMAND: &str = "t3-prepared-compaction";
/// `BACKGROUND_COMPACTION_START_RATIO`: where Codex starts its own.
const START_RATIO: f64 = 0.65;
/// `PI_BACKGROUND_COMPACTION_TIMEOUT_MS`.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// What a live Pi reports and holds for background compaction.
#[derive(Default)]
pub(super) struct Bridge {
    /// The model Pi runs and the context size at which it compacts.
    point: Mutex<Option<(String, i64)>>,
    reporting: AtomicBool,
    /// The extension may hold a prepared compaction.
    installed: AtomicBool,
    compacting: AtomicBool,
    compactions: AtomicU64,
    /// Models a Pi without extensions cannot load.
    unsupported: Mutex<HashSet<String>>,
    /// Hand-offs and clears reach the extension in the order decided here.
    hand_off: tokio::sync::Mutex<()>,
}

impl Bridge {
    pub(super) fn compaction_started(&self) {
        self.compacting.store(true, Ordering::SeqCst);
        self.compactions.fetch_add(1, Ordering::SeqCst);
    }

    /// `true` when the extension may still hold a compaction to clear.
    pub(super) fn compaction_ended(&self) -> bool {
        self.compacting.store(false, Ordering::SeqCst);
        self.installed.load(Ordering::SeqCst)
    }

    pub(super) fn point_reported(&self, status: &Value) {
        let point = status["statusText"]
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or_default();
        if point["cleared"] == true {
            self.installed.store(false, Ordering::SeqCst);
        }
        *lock(&self.point) = str_field(&point, "model")
            .map(str::to_owned)
            .zip(point["tokens"].as_i64().filter(|tokens| *tokens > 0));
    }

    pub(super) fn forget_point(&self) {
        lock(&self.point).take();
    }

    /// `compactionThreshold`.
    fn threshold(&self) -> Option<i64> {
        let (model, tokens) = lock(&self.point).clone()?;
        (!lock(&self.unsupported).contains(&model)).then_some(tokens)
    }
}

pub(super) fn enabled(providers: &Providers) -> bool {
    is_on(&crate::server_config::read_settings(
        &providers.engine().config.settings_path(),
    ))
}

fn is_on(settings: &Map<String, Value>) -> bool {
    settings.get("backgroundCompactionEnabled") == Some(&Value::Bool(true))
}

fn model_key(state: &Value) -> Option<(String, String)> {
    let part = |key: &str| str_field(&state["model"], key).map(str::to_owned);
    part("provider").zip(part("id"))
}

impl PiSession {
    fn holds(&self, file: &str) -> bool {
        !self.gone.load(Ordering::SeqCst) && *lock(&self.native_thread_id) == file
    }

    /// `handPreparedCompaction`; `None` clears what the extension holds.
    async fn hand_compaction(&self, prepared: Option<(&Value, u64)>) -> Result<(), String> {
        let bridge = &self.compaction;
        let _order = bridge.hand_off.lock().await;
        let mut message = format!("/{PREPARED_COMMAND}");
        if let Some((payload, compactions_at_copy)) = prepared {
            if bridge.compacting.load(Ordering::SeqCst)
                || bridge.compactions.load(Ordering::SeqCst) != compactions_at_copy
            {
                return Err("Pi compacted by itself since the copy was taken".into());
            }
            bridge.installed.store(true, Ordering::SeqCst);
            message.push(' ');
            message
                .push_str(&base64::engine::general_purpose::STANDARD.encode(payload.to_string()));
        }
        let result = self
            .request(
                json!({"type": "prompt", "message": message}),
                REQUEST_TIMEOUT,
            )
            .await?;
        if str_field(&result, "disposition").is_some_and(|taken| taken != "handled") {
            return Err("T3 Code's Pi extension did not take the prepared compaction".into());
        }
        if prepared.is_none() {
            bridge.installed.store(false, Ordering::SeqCst);
        }
        Ok(())
    }

    /// `clearPreparedCompaction`.
    pub(super) async fn clear_compaction(&self) {
        let bridge = &self.compaction;
        if !self.gone.load(Ordering::SeqCst)
            && !bridge.compacting.load(Ordering::SeqCst)
            && bridge.installed.load(Ordering::SeqCst)
        {
            let _ = self.hand_compaction(None).await;
        }
    }

    /// `syncBackgroundCompaction`, before every turn. Without it Pi compacts as before.
    pub(super) async fn sync_compaction(&self, providers: &Providers, continuation: bool) {
        let bridge = &self.compaction;
        let ask = |message: String| {
            self.request(
                json!({"type": "prompt", "message": message}),
                REQUEST_TIMEOUT,
            )
        };
        if enabled(providers) {
            // Every turn: the setting can be turned on, or the extension reloaded, mid-session.
            if !continuation && ask(format!("/{POINT_COMMAND}")).await.is_ok() {
                bridge.reporting.store(true, Ordering::SeqCst);
            }
            return;
        }
        self.clear_compaction().await;
        if bridge.reporting.load(Ordering::SeqCst)
            && ask(format!("/{POINT_COMMAND} off")).await.is_ok()
        {
            bridge.reporting.store(false, Ordering::SeqCst);
        }
    }

    /// `prepareCompaction`; ends early when `dropped` resolves or the session closes.
    async fn prepare_compaction(
        &self,
        providers: &Providers,
        file: &str,
        mut dropped: oneshot::Receiver<()>,
    ) -> Result<(), Failure> {
        let mut handed = false;
        let mut ended = self.ended.subscribe();
        let prepared = tokio::select! {
            result = self.compact_copy(providers, file, &mut handed) => result.map_err(Failure::Failed),
            _ = &mut dropped => Err(Failure::Dropped),
            _ = ended.wait_for(|ended| *ended) => Err(Failure::Dropped),
        };
        // A summary the live Pi may hold must not outlive a prepare that did not return it.
        if prepared.is_err() && handed {
            self.clear_compaction().await;
        }
        prepared
    }

    async fn compact_copy(
        &self,
        providers: &Providers,
        file: &str,
        handed: &mut bool,
    ) -> Result<(), String> {
        if !self.holds(file) {
            return Err("Pi is not running this session, so it cannot compact a copy of it".into());
        }
        let bridge = &self.compaction;
        let open = |state: &Value| {
            str_field(state, "sessionFile").map(|open| resolve(&self.cwd, open))
                == Some(file.into())
        };
        let live = self
            .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
            .await?;
        if !open(&live) {
            return Err("Pi moved to another session file".into());
        }
        let (provider, model_id) = model_key(&live).ok_or("Pi has no model to compact with")?;
        let model = format!("{provider}/{model_id}");
        if lock(&bridge.unsupported).contains(&model) {
            return Err(format!("Pi cannot load {model} without extensions"));
        }
        let compactions_at_copy = bridge.compactions.load(Ordering::SeqCst);
        let unreadable =
            |error: std::io::Error| format!("Pi could not compact a copy of the session: {error}");
        let dir = tempfile::Builder::new()
            .prefix("t3-pi-compaction-")
            .tempdir()
            .map_err(unreadable)?;
        let snapshot = dir.path().join("snapshot.jsonl");
        let leaf_id = cut_snapshot(file, &snapshot).await.map_err(unreadable)?;
        let leaf_id = leaf_id.ok_or("Pi's session has nothing to compact")?;
        let copy = super::pi_history::short_lived(
            providers,
            &self.instance_id,
            &self.cwd,
            &[
                "--session-dir",
                &dir.path().display().to_string(),
                "--fork",
                &snapshot.display().to_string(),
            ],
        )?;
        let compacted = async {
            copy.request(
                json!({"type": "set_model", "provider": provider, "modelId": model_id}),
                REQUEST_TIMEOUT,
            )
            .await
            .inspect_err(|_| {
                lock(&bridge.unsupported).insert(model.clone());
            })?;
            if let Some(level) = str_field(&live, "thinkingLevel") {
                copy.request(
                    json!({"type": "set_thinking_level", "level": level}),
                    REQUEST_TIMEOUT,
                )
                .await?;
            }
            copy.request(json!({"type": "compact"}), COMPACT_TIMEOUT)
                .await
        };
        // Dropping the client on the way out kills the copy's process group.
        let compacted = compacted.await;
        copy.terminate().await;
        let compacted = compacted?;
        let tokens = |key: &str| compacted[key].as_i64().filter(|count| *count >= 0);
        let (Some(summary), Some(first_kept), Some(before), Some(after)) = (
            str_field(&compacted, "summary"),
            str_field(&compacted, "firstKeptEntryId"),
            tokens("tokensBefore"),
            tokens("estimatedTokensAfter"),
        ) else {
            return Err("Pi did not compact the copy".into());
        };
        if !enabled(providers) {
            return Err("Background compaction turned off".into());
        }
        // The copy took minutes; a summary for another file or model must not reach Pi.
        let now = self
            .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
            .await?;
        if !open(&now) || model_key(&now) != Some((provider.clone(), model_id.clone())) {
            return Err("Pi changed session or model while the copy compacted".into());
        }
        let mut payload = json!({
            // The extension compares against Pi's own, possibly cwd-relative, session path.
            "sessionFile": str_field(&now, "sessionFile").unwrap_or(file),
            "model": model,
            "leafId": leaf_id,
            "summary": summary,
            "firstKeptEntryId": first_kept,
            "tokensBefore": before,
            "estimatedTokensAfter": after,
        });
        for key in ["usage", "details"] {
            if let Some(value) = compacted.get(key) {
                payload[key] = value.clone();
            }
        }
        *handed = true;
        self.hand_compaction(Some((&payload, compactions_at_copy)))
            .await
    }
}

/// Copies the complete lines of a session, since Pi repairs a torn last line by appending to the
/// file it reads. Returns the id of the last entry.
async fn cut_snapshot(file: &str, snapshot: &Path) -> std::io::Result<Option<String>> {
    let mut bytes = tokio::fs::read(file).await?;
    let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return Ok(None);
    };
    let from = bytes[..end]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let leaf = serde_json::from_slice::<Value>(&bytes[from..end])
        .ok()
        .and_then(|line| super::pi_history::entry_id(&line));
    if leaf.is_some() {
        bytes.truncate(end + 1);
        tokio::fs::write(snapshot, bytes).await?;
    }
    Ok(leaf)
}

enum Failure {
    /// The session moved on, so the copy is of no use.
    Dropped,
    Failed(String),
}

/// What a copy was made from, to tell whether the session moved on since.
struct Source {
    session: Arc<PiSession>,
    native_id: String,
    selection: Value,
}

struct Entry {
    attempt: u64,
    thread_id: String,
    /// `None` until the prepare has read what it copies; any change to the thread drops it then.
    source: Option<Source>,
    ready: bool,
    /// Dropping the entry ends the prepare that waits on it.
    _alive: oneshot::Sender<()>,
}

#[derive(Default)]
struct Board {
    entries: HashMap<String, Entry>,
    attempts: u64,
    /// Provider threads whose prepare has not unwound yet.
    preparing: HashSet<String>,
    /// A failed prepare is not retried until the provider thread starts another run.
    failed: HashMap<String, String>,
}

/// `invalidatesBackgroundCompaction`.
fn invalidates(provider_thread_id: &str, entry: &Entry, event: &Event) -> bool {
    let payload = &event.payload;
    let same_thread = event.thread_id == entry.thread_id;
    let same_provider_thread = payload["providerThreadId"] == provider_thread_id;
    let moved_on = |moved: &dyn Fn(&Source) -> bool| entry.source.as_ref().is_none_or(moved);
    match event.kind {
        "provider-thread.updated" => {
            payload["id"] == provider_thread_id
                && moved_on(&|source| {
                    payload["providerSessionId"] != source.session.id.as_str()
                        || payload["nativeThreadRef"]["nativeId"] != source.native_id.as_str()
                })
        }
        "turn-item.updated" => payload["type"] == "compaction" && same_provider_thread,
        "run.created" => {
            same_thread
                && moved_on(&|source| {
                    !same_provider_thread
                        || !same_selection(&payload["modelSelection"], &source.selection)
                })
        }
        "thread.model-selection-updated" => {
            same_thread
                && moved_on(&|source| {
                    !same_selection(&payload["modelSelection"], &source.selection)
                })
        }
        "provider-session.detached" => {
            same_thread
                && moved_on(&|source| payload["providerSessionId"] == source.session.id.as_str())
        }
        "provider-session.updated" => {
            same_thread
                && moved_on(&|source| payload["id"] == source.session.id.as_str())
                && matches!(payload["status"].as_str(), Some("stopped" | "error"))
        }
        "run.updated" => same_provider_thread && payload["status"] == "interrupted",
        "thread.archived" | "thread.deleted" | "thread.provider-switched" => same_thread,
        _ => false,
    }
}

struct Scheduler {
    providers: Arc<Providers>,
    board: Mutex<Board>,
}

pub fn start(state: &SharedState) {
    let scheduler = Arc::new(Scheduler {
        providers: state.orchestrator.providers.clone(),
        board: Mutex::default(),
    });
    let mut published = state.orchestrator.engine.subscribe();
    let mut settings = state.host.settings.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                commit = published.recv() => match commit {
                    Ok(commit) => {
                        if let Published::Thread { events, .. } = &*commit {
                            for stored in events {
                                scheduler.on_event(&stored.event).await;
                            }
                        }
                    }
                    // A change that went by unseen may have outdated any of them.
                    Err(RecvError::Lagged(_)) => scheduler.drop_where(None, |_, _| true),
                    Err(RecvError::Closed) => return,
                },
                changed = settings.recv() => match changed {
                    Ok(settings) if !is_on(&settings) => scheduler.drop_where(None, |_, _| true),
                    Err(RecvError::Closed) => return,
                    _ => {}
                },
            }
        }
    });
}

impl Scheduler {
    fn drop_where(&self, event: Option<&Event>, outdated: impl Fn(&str, &Entry) -> bool) {
        let dropped: Vec<Entry> = lock(&self.board)
            .entries
            .extract_if(|id, entry| outdated(id, entry))
            .map(|(_, entry)| entry)
            .collect();
        // Pi consumes its own copy when it compacts. Clearing it then would race the extension.
        let consumed = event.is_some_and(|event| event.kind == "turn-item.updated");
        for source in dropped
            .into_iter()
            .filter(|entry| entry.ready && !consumed)
            .filter_map(|entry| entry.source)
        {
            tokio::spawn(async move { source.session.clear_compaction().await });
        }
    }

    async fn on_event(self: &Arc<Self>, event: &Event) {
        if !lock(&self.board).entries.is_empty() {
            self.drop_where(Some(event), |id, entry| invalidates(id, entry, event));
        }
        let turn = &event.payload;
        if event.kind != "provider-turn.updated" || turn["status"] != "running" {
            return;
        }
        let (Some(used), Some(id), Some(attempt_id), Some(run_id)) = (
            turn["tokenUsage"]["usedTokens"].as_f64(),
            str_field(turn, "providerThreadId"),
            str_field(turn, "runAttemptId"),
            event.run_id.clone(),
        ) else {
            return;
        };
        let Some(session) = self.providers.pi.of_provider_thread(id).await else {
            return;
        };
        let bridge = &session.compaction;
        if bridge
            .threshold()
            .is_none_or(|threshold| used < START_RATIO * threshold as f64)
            || !enabled(&self.providers)
        {
            return;
        }
        let (alive, dropped) = oneshot::channel();
        let attempt = {
            let mut board = lock(&self.board);
            if let Some(entry) = board.entries.get(id) {
                if !entry.ready || bridge.installed.load(Ordering::SeqCst) {
                    return;
                }
                board.entries.remove(id);
            }
            if board.preparing.contains(id)
                || board.failed.get(id).map(String::as_str) == Some(attempt_id)
            {
                return;
            }
            board.failed.remove(id);
            board.preparing.insert(id.to_owned());
            board.attempts += 1;
            let attempt = board.attempts;
            board.entries.insert(
                id.to_owned(),
                Entry {
                    attempt,
                    thread_id: event.thread_id.clone(),
                    source: None,
                    ready: false,
                    _alive: alive,
                },
            );
            attempt
        };
        let (scheduler, id, attempt_id) = (self.clone(), id.to_owned(), attempt_id.to_owned());
        tokio::spawn(async move {
            scheduler
                .prepare(&session, &id, &run_id, &attempt_id, attempt, dropped)
                .await;
            lock(&scheduler.board).preparing.remove(&id);
        });
    }

    /// `prepare`: reads what the copy is made from, makes it, and keeps it while it is current.
    async fn prepare(
        &self,
        session: &Arc<PiSession>,
        id: &str,
        run_id: &str,
        attempt_id: &str,
        attempt: u64,
        dropped: oneshot::Receiver<()>,
    ) {
        let mine = |entry: &Entry| entry.attempt == attempt;
        let result = match self.source(session, id, run_id, attempt_id).await {
            Some(source) => {
                let native_id = source.native_id.clone();
                {
                    let mut board = lock(&self.board);
                    let Some(entry) = board.entries.get_mut(id).filter(|entry| mine(entry)) else {
                        return;
                    };
                    entry.source = Some(source);
                }
                session
                    .prepare_compaction(&self.providers, &native_id, dropped)
                    .await
            }
            None => Err(Failure::Dropped),
        };
        if self.keep(id, attempt_id, attempt, result) {
            session.clear_compaction().await;
        }
    }

    /// Records how the copy went; true when it was made for work that is no longer current.
    fn keep(&self, id: &str, attempt_id: &str, attempt: u64, result: Result<(), Failure>) -> bool {
        let mut board = lock(&self.board);
        let current = board.entries.get_mut(id);
        let current = current.filter(|entry| entry.attempt == attempt);
        match (result, current) {
            (Ok(()), Some(entry)) => entry.ready = true,
            (Ok(()), None) => return true,
            (Err(failure), current) => {
                if current.is_some() {
                    board.entries.remove(id);
                }
                if let Failure::Failed(error) = failure {
                    board.failed.insert(id.to_owned(), attempt_id.to_owned());
                    eprintln!("provider: background compaction failed: {error}");
                }
            }
        }
        false
    }

    async fn source(
        &self,
        session: &Arc<PiSession>,
        id: &str,
        run_id: &str,
        attempt_id: &str,
    ) -> Option<Source> {
        let keys = (run_id.to_owned(), id.to_owned());
        let (run, thread) = self
            .providers
            .engine()
            .read(move |connection| {
                let (run_id, id) = &keys;
                let read = |table, key, id: &str| read_payload(connection, table, key, id);
                Ok((
                    read("orchestration_v2_projection_runs", "run_id", run_id)?,
                    read(
                        "orchestration_v2_projection_provider_threads",
                        "provider_thread_id",
                        id,
                    )?,
                ))
            })
            .await
            .ok()?;
        let (run, thread) = (run?, thread?);
        let current = run["status"] == "running"
            && run["activeAttemptId"] == attempt_id
            && run["providerThreadId"] == id
            && thread["providerSessionId"] == session.id.as_str();
        current.then_some(Source {
            session: session.clone(),
            native_id: str_field(&thread["nativeThreadRef"], "nativeId")?.to_owned(),
            selection: run["modelSelection"].clone(),
        })
    }
}
