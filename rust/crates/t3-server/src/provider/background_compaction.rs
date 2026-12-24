//! A provider's own compaction run on a copy of a session while its turn keeps working, taken by
//! a later turn start (`BackgroundCompactionService`, `BackgroundCompaction`). Behind the beta
//! setting `backgroundCompactionEnabled`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, oneshot};

use super::pi::PiSession;
use super::{ProviderError, Providers, RunStartContext, failed, lock, opencode1, read_payload};
use crate::SharedState;
use crate::orchestration::engine::Published;
use crate::orchestration::handoff_turn::{self, Records};
use crate::orchestration::sink::Event;
use crate::orchestration::switch::same_selection;
use crate::orchestration::{handoff, manual_resume, str_field};

/// `BACKGROUND_COMPACTION_START_RATIO`: where Codex starts its own.
const START_RATIO: f64 = 0.65;

pub(super) fn enabled(providers: &Providers) -> bool {
    is_on(&crate::server_config::read_settings(
        &providers.engine().config.settings_path(),
    ))
}

fn is_on(settings: &Map<String, Value>) -> bool {
    settings.get("backgroundCompactionEnabled") == Some(&Value::Bool(true))
}

/// `ProviderAdapterV2PreparedCompaction`.
#[derive(Default)]
pub(super) struct Prepared {
    pub native_id: String,
    pub source_native_id: String,
    pub cut_point: String,
    /// The copy's size after its compaction, and what the source held at the cut.
    pub after_tokens: Option<f64>,
    pub tokens_at_cut: Option<f64>,
    pub opencode: super::opencode1_compaction::Copy,
}

pub(super) enum Failure {
    /// The session moved on, so the copy is of no use.
    Dropped,
    Failed(String),
}

/// The session a copy is made by, and the only one that can take it.
#[derive(Clone)]
enum Owner {
    Pi(Arc<PiSession>),
    /// Its CLI is replaced while the session lives, so it is looked up when needed.
    Claude(String),
    OpenCode(Arc<opencode1::Session>),
}

impl Owner {
    async fn find(
        providers: &Providers,
        driver: &str,
        provider_session_id: &str,
        provider_thread_id: &str,
    ) -> Option<Self> {
        match driver {
            "pi" => providers
                .pi
                .of_provider_thread(provider_thread_id)
                .await
                .filter(|session| session.id == provider_session_id)
                .map(Self::Pi),
            "claudeAgent" => providers
                .claude
                .has(provider_session_id)
                .await
                .then(|| Self::Claude(provider_session_id.to_owned())),
            "opencode" => providers
                .opencode
                .v1
                .get(provider_session_id)
                .await
                .map(Self::OpenCode),
            _ => None,
        }
    }

    /// `compactionRequiresUnpinnedHead`.
    fn requires_unpinned_head(&self) -> bool {
        matches!(self, Self::Claude(_))
    }

    /// `applyPreparedCompaction` exists: Pi's own extension takes its copy.
    fn applies(&self) -> bool {
        !matches!(self, Self::Pi(_))
    }

    /// `isInstalled`.
    fn holds_copy(&self) -> bool {
        match self {
            Self::Pi(session) => session.compaction.is_installed(),
            _ => true,
        }
    }

    /// `compactionThreshold`.
    async fn threshold(&self, providers: &Providers, native_id: &str) -> Option<f64> {
        let threshold = match self {
            Self::Pi(session) => session.compaction.threshold(),
            Self::Claude(id) => providers.claude.compaction_threshold(id, native_id).await,
            Self::OpenCode(session) => session.compaction_threshold(native_id),
        };
        threshold.map(|tokens| tokens as f64)
    }

    async fn prepare(
        &self,
        providers: &Arc<Providers>,
        source: &Source,
        dropped: oneshot::Receiver<()>,
    ) -> Result<Prepared, Failure> {
        match self {
            Self::Pi(session) => session
                .prepare_compaction(providers, &source.native_id, dropped)
                .await
                .map(|()| Prepared {
                    native_id: source.native_id.clone(),
                    source_native_id: source.native_id.clone(),
                    ..Prepared::default()
                }),
            Self::Claude(id) => {
                super::claude_compaction::prepare(providers, id, source, dropped).await
            }
            Self::OpenCode(session) => session.prepare_compaction(source, dropped).await,
        }
    }

    async fn discard(&self, providers: &Providers, source: &Source, prepared: &Prepared) {
        match self {
            Self::Pi(session) => session.clear_compaction().await,
            Self::Claude(_) => {
                super::claude_compaction::discard(providers, &source.instance_id, prepared).await;
            }
            Self::OpenCode(session) => session.discard_compaction(prepared).await,
        }
    }

    /// The provider thread on the copy; `None` when the session moved past what the copy holds.
    async fn apply(
        &self,
        providers: &Arc<Providers>,
        thread: &Value,
        copy: &Ready,
    ) -> Result<Option<Value>, String> {
        match self {
            Self::Pi(_) => Ok(None),
            Self::Claude(id) => {
                let instance = &copy.source.instance_id;
                super::claude_compaction::apply(providers, id, instance, thread, &copy.prepared)
                    .await
            }
            Self::OpenCode(session) => {
                session
                    .apply_compaction(thread, &copy.prepared, &copy.source.selection)
                    .await
            }
        }
    }
}

/// `BackgroundCompactionSource`: what a copy was made from, to tell whether the session moved on.
pub(super) struct Source {
    pub provider_session_id: String,
    pub instance_id: String,
    pub native_id: String,
    pub selection: Value,
    requires_unpinned_head: bool,
    /// The session's context size when the copy was cut.
    used_tokens: f64,
}

struct Ready {
    owner: Owner,
    source: Arc<Source>,
    prepared: Arc<Prepared>,
}

impl Ready {
    async fn discard(&self, providers: &Providers) {
        self.owner
            .discard(providers, &self.source, &self.prepared)
            .await;
    }
}

enum Phase {
    /// Registered before the prepare has read what it copies; any change to the thread drops it.
    Starting,
    Preparing(Arc<Source>),
    Ready(Arc<Ready>),
    /// A turn start took it, and cleans up after itself.
    Applying(Arc<Ready>),
}

struct Entry {
    attempt: u64,
    thread_id: String,
    phase: Phase,
    /// Dropping the entry ends the prepare that waits on it.
    _alive: oneshot::Sender<()>,
}

impl Entry {
    fn source(&self) -> Option<&Source> {
        match &self.phase {
            Phase::Starting => None,
            Phase::Preparing(source) => Some(source),
            Phase::Ready(ready) | Phase::Applying(ready) => Some(&ready.source),
        }
    }
}

#[derive(Default)]
struct Board {
    entries: HashMap<String, Entry>,
    attempts: u64,
    /// Provider threads whose prepare has not unwound yet.
    preparing: HashSet<String>,
    /// A failed prepare is not retried until the provider thread starts another run.
    failed: HashMap<String, String>,
    /// Provider threads whose session cannot prepare one; a session change may add the ability.
    unsupported: HashSet<String>,
    /// Where to ask for the compaction point when token usage leaves it out.
    owners: HashMap<String, (Owner, String)>,
    closed: bool,
}

/// At most one background compaction per provider thread, in memory: a restart loses them and the
/// thread compacts as it did before. Turn start takes a ready one; the watcher fills and drops them.
#[derive(Default)]
pub(crate) struct Compactions {
    board: Mutex<Board>,
    /// A prepare or a discard ended.
    settled: Notify,
}

/// `invalidatesBackgroundCompaction`.
fn invalidates(provider_thread_id: &str, entry: &Entry, event: &Event) -> bool {
    let payload = &event.payload;
    let same_thread = event.thread_id == entry.thread_id;
    let same_provider_thread = payload["providerThreadId"] == provider_thread_id;
    let moved_on = |moved: &dyn Fn(&Source) -> bool| entry.source().is_none_or(moved);
    match event.kind {
        "provider-thread.updated" => {
            payload["id"] == provider_thread_id
                && moved_on(&|source| {
                    payload["providerSessionId"] != source.provider_session_id.as_str()
                        || payload["nativeThreadRef"]["nativeId"] != source.native_id.as_str()
                        || (source.requires_unpinned_head
                            && !payload["nativeConversationHeadRef"].is_null())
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
                && moved_on(&|source| {
                    payload["providerSessionId"] == source.provider_session_id.as_str()
                })
        }
        "provider-session.updated" => {
            same_thread
                && moved_on(&|source| payload["id"] == source.provider_session_id.as_str())
                && matches!(payload["status"].as_str(), Some("stopped" | "error"))
        }
        "run.updated" => same_provider_thread && payload["status"] == "interrupted",
        "thread.archived" | "thread.deleted" | "thread.provider-switched" => same_thread,
        _ => false,
    }
}

pub fn start(state: &SharedState) {
    let providers = state.orchestrator.providers.clone();
    let mut published = state.orchestrator.engine.subscribe();
    let mut settings = state.host.settings.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                commit = published.recv() => match commit {
                    Ok(commit) => {
                        if let Published::Thread { events, .. } = &*commit {
                            for stored in events {
                                on_event(&providers, &stored.event).await;
                            }
                        }
                    }
                    // A change that went by unseen may have outdated any of them.
                    Err(RecvError::Lagged(_)) => {
                        providers.compactions.forget_sessions();
                        drop_where(&providers, None, |_, _| true);
                    }
                    Err(RecvError::Closed) => return,
                },
                changed = settings.recv() => match changed {
                    Ok(settings) if !is_on(&settings) => drop_where(&providers, None, |_, _| true),
                    Err(RecvError::Closed) => return,
                    _ => {}
                },
            }
        }
    });
}

impl Compactions {
    fn forget_sessions(&self) {
        let mut board = lock(&self.board);
        board.unsupported.clear();
        board.owners.clear();
    }

    fn ready(&self, id: &str) -> Option<Arc<Ready>> {
        match &lock(&self.board).entries.get(id)?.phase {
            Phase::Ready(ready) => Some(ready.clone()),
            _ => None,
        }
    }

    /// Marks it applying; false when the watcher dropped it first.
    fn take(&self, id: &str, copy: &Arc<Ready>) -> bool {
        let mut board = lock(&self.board);
        let Some(entry) = board.entries.get_mut(id) else {
            return false;
        };
        let ready = matches!(&entry.phase, Phase::Ready(ready) if Arc::ptr_eq(ready, copy));
        if ready {
            entry.phase = Phase::Applying(copy.clone());
        }
        ready
    }

    /// Removes a taken one; false when the watcher dropped it while it was applied.
    fn release(&self, id: &str, copy: &Arc<Ready>) -> bool {
        let mut board = lock(&self.board);
        let held = board.entries.get(id).is_some_and(
            |entry| matches!(&entry.phase, Phase::Applying(taken) if Arc::ptr_eq(taken, copy)),
        );
        if held {
            board.entries.remove(id);
        }
        held
    }

    /// Drops every copy and waits for the prepares and discards that own one to finish.
    pub(super) async fn shutdown(&self, providers: &Providers) {
        let dropped: Vec<Entry> = {
            let mut board = lock(&self.board);
            board.closed = true;
            board.entries.drain().map(|(_, entry)| entry).collect()
        };
        futures_util::future::join_all(dropped.iter().map(|entry| async move {
            if let Phase::Ready(ready) = &entry.phase {
                ready.discard(providers).await;
            }
        }))
        .await;
        // The prepares wait on their entries.
        drop(dropped);
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if lock(&self.board).preparing.is_empty() {
                return;
            }
            settled.await;
        }
    }
}

fn drop_where(
    providers: &Arc<Providers>,
    event: Option<&Event>,
    outdated: impl Fn(&str, &Entry) -> bool,
) {
    let dropped: Vec<Entry> = lock(&providers.compactions.board)
        .entries
        .extract_if(|id, entry| outdated(id, entry))
        .map(|(_, entry)| entry)
        .collect();
    // Pi consumes its own copy when it compacts. Clearing it then would race the extension.
    let compacted = event.is_some_and(|event| event.kind == "turn-item.updated");
    for entry in dropped {
        if let Phase::Ready(ready) = entry.phase
            && (!compacted || ready.owner.applies())
        {
            // A busy harness can take seconds, and every thread's events wait on this loop.
            let providers = providers.clone();
            tokio::spawn(async move { ready.discard(&providers).await });
        }
    }
}

async fn on_event(providers: &Arc<Providers>, event: &Event) {
    let compactions = &providers.compactions;
    if !lock(&compactions.board).entries.is_empty() {
        drop_where(providers, Some(event), |id, entry| {
            invalidates(id, entry, event)
        });
    }
    let turn = &event.payload;
    match event.kind {
        "provider-session.attached" | "provider-session.updated" | "provider-session.detached" => {
            compactions.forget_sessions();
            return;
        }
        "provider-thread.updated" => {
            if let Some(id) = turn["id"].as_str() {
                lock(&compactions.board).owners.remove(id);
            }
            return;
        }
        "provider-turn.updated" if turn["status"] == "running" => {}
        _ => return,
    }
    let usage = &turn["tokenUsage"];
    let (Some(used), Some(id), Some(attempt_id)) = (
        usage["usedTokens"].as_f64(),
        str_field(turn, "providerThreadId"),
        str_field(turn, "runAttemptId"),
    ) else {
        return;
    };
    {
        let mut board = lock(&compactions.board);
        if board.closed || board.unsupported.contains(id) {
            return;
        }
        if let Some(entry) = board.entries.get(id) {
            let consumed = matches!(&entry.phase, Phase::Ready(ready) if !ready.owner.holds_copy());
            if !consumed {
                return;
            }
            board.entries.remove(id);
        }
    }
    if !enabled(providers) {
        return;
    }
    let threshold = match usage["autoCompactThreshold"].as_f64() {
        Some(threshold) => Some(threshold),
        None => session_threshold(providers, id).await,
    };
    if threshold.is_none_or(|threshold| used < START_RATIO * threshold) {
        return;
    }
    let (alive, dropped) = oneshot::channel();
    let attempt = {
        let mut board = lock(&compactions.board);
        if board.closed
            || board.preparing.contains(id)
            || board.entries.contains_key(id)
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
                phase: Phase::Starting,
                _alive: alive,
            },
        );
        attempt
    };
    let start = Start {
        id: id.to_owned(),
        run_id: event.run_id.clone(),
        attempt_id: attempt_id.to_owned(),
        used_tokens: used,
        attempt,
    };
    let providers = providers.clone();
    tokio::spawn(async move {
        prepare(&providers, &start, dropped).await;
        lock(&providers.compactions.board)
            .preparing
            .remove(&start.id);
        providers.compactions.settled.notify_waiters();
    });
}

/// `sessionThreshold`: the point the session reports when its token usage does not.
async fn session_threshold(providers: &Arc<Providers>, id: &str) -> Option<f64> {
    let known = lock(&providers.compactions.board).owners.get(id).cloned();
    let (owner, native_id) = match known {
        Some(known) => known,
        None => {
            let thread = provider_thread(providers, id).await?;
            let native_id = thread["nativeThreadRef"]["nativeId"].as_str()?.to_owned();
            let found = Owner::find(
                providers,
                thread["driver"].as_str().unwrap_or_default(),
                thread["providerSessionId"].as_str()?,
                id,
            )
            .await;
            let mut board = lock(&providers.compactions.board);
            let Some(owner) = found else {
                board.unsupported.insert(id.to_owned());
                return None;
            };
            let known = (owner, native_id);
            board.owners.insert(id.to_owned(), known.clone());
            known
        }
    };
    owner.threshold(providers, &native_id).await
}

async fn provider_thread(providers: &Providers, id: &str) -> Option<Value> {
    let id = id.to_owned();
    let thread = providers.engine().read(move |connection| {
        read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            &id,
        )
    });
    thread.await.ok()?
}

struct Start {
    id: String,
    run_id: Option<String>,
    attempt_id: String,
    used_tokens: f64,
    attempt: u64,
}

/// `prepare`: reads what the copy is made from, makes it, and keeps it while it is current.
async fn prepare(providers: &Arc<Providers>, start: &Start, dropped: oneshot::Receiver<()>) {
    let board = &providers.compactions.board;
    let found = match source(providers, start).await {
        Some((owner, source)) => {
            let source = Arc::new(source);
            let mut board = lock(board);
            let entry = board.entries.get_mut(&start.id);
            entry
                .filter(|entry| entry.attempt == start.attempt)
                .map(|entry| {
                    entry.phase = Phase::Preparing(source.clone());
                    (owner, source)
                })
        }
        None => None,
    };
    let result = match &found {
        Some((owner, source)) => owner.prepare(providers, source, dropped).await,
        None => Err(Failure::Dropped),
    };
    let unused = {
        let mut board = lock(board);
        let current = board.entries.get_mut(&start.id);
        let current = current.filter(|entry| entry.attempt == start.attempt);
        match (result, found) {
            (Ok(prepared), Some((owner, source))) => {
                let ready = Arc::new(Ready {
                    owner,
                    source,
                    prepared: Arc::new(prepared),
                });
                match current {
                    Some(entry) => {
                        entry.phase = Phase::Ready(ready);
                        None
                    }
                    None => Some(ready),
                }
            }
            (result, _) => {
                if current.is_some() {
                    board.entries.remove(&start.id);
                }
                if let Err(Failure::Failed(error)) = result {
                    board
                        .failed
                        .insert(start.id.clone(), start.attempt_id.clone());
                    eprintln!("provider: background compaction failed: {error}");
                }
                None
            }
        }
    };
    if let Some(ready) = unused {
        ready.discard(providers).await;
    }
}

async fn source(providers: &Arc<Providers>, start: &Start) -> Option<(Owner, Source)> {
    // The entry exists now, so turning the setting off from here on drops it.
    if !enabled(providers) {
        return None;
    }
    let keys = (
        start.run_id.clone(),
        start.attempt_id.clone(),
        start.id.clone(),
    );
    let (run, thread) = providers
        .engine()
        .read(move |connection| {
            let (run_id, attempt_id, id) = &keys;
            let run_id = match run_id {
                Some(run_id) => Some(run_id.clone()),
                None => read_payload(
                    connection,
                    "orchestration_v2_projection_run_attempts",
                    "run_attempt_id",
                    attempt_id,
                )?
                .and_then(|attempt| str_field(&attempt, "runId").map(str::to_owned)),
            };
            let run = match run_id {
                Some(run_id) => read_payload(
                    connection,
                    "orchestration_v2_projection_runs",
                    "run_id",
                    &run_id,
                )?,
                None => None,
            };
            let thread = read_payload(
                connection,
                "orchestration_v2_projection_provider_threads",
                "provider_thread_id",
                id,
            )?;
            Ok((run, thread))
        })
        .await
        .ok()?;
    let (run, thread) = (run?, thread?);
    if run["status"] != "running"
        || run["activeAttemptId"] != start.attempt_id.as_str()
        || run["providerThreadId"] != start.id.as_str()
    {
        return None;
    }
    let native_id = thread["nativeThreadRef"]["nativeId"].as_str()?.to_owned();
    let provider_session_id = thread["providerSessionId"].as_str()?.to_owned();
    let driver = thread["driver"].as_str().unwrap_or_default();
    let Some(owner) = Owner::find(providers, driver, &provider_session_id, &start.id).await else {
        lock(&providers.compactions.board)
            .unsupported
            .insert(start.id.clone());
        return None;
    };
    let requires_unpinned_head = owner.requires_unpinned_head();
    if requires_unpinned_head && !thread["nativeConversationHeadRef"].is_null() {
        return None;
    }
    let source = Source {
        provider_session_id,
        instance_id: str_field(&run, "providerInstanceId")
            .unwrap_or_default()
            .to_owned(),
        native_id,
        selection: run["modelSelection"].clone(),
        requires_unpinned_head,
        used_tokens: start.used_tokens,
    };
    Some((owner, source))
}

/// `backgroundCompactionMatches`: the run about to start may use the copy.
fn matches_run(source: &Source, thread: &Value, run: &Value) -> bool {
    thread["providerSessionId"] == source.provider_session_id.as_str()
        && thread["nativeThreadRef"]["nativeId"] == source.native_id.as_str()
        && (!source.requires_unpinned_head || thread["nativeConversationHeadRef"].is_null())
        && run["providerInstanceId"] == source.instance_id.as_str()
        && same_selection(&run["modelSelection"], &source.selection)
}

/// `providerThreadUsageByRun`: the last reported usage of each earlier run on the provider
/// thread, oldest run first. Only runs still in the history count, and none from before its
/// latest compaction.
fn usage_by_run<'a>(
    records: &'a Records,
    compactions: &[Value],
    provider_thread_id: &str,
    before: i64,
) -> Vec<&'a Value> {
    let ordinals: HashMap<&str, i64> = records
        .runs
        .iter()
        .filter(|run| run["status"] != "rolled_back")
        .filter_map(|run| Some((run["id"].as_str()?, run["ordinal"].as_i64()?)))
        .filter(|(_, ordinal)| *ordinal < before)
        .collect();
    let compacted_at = compactions
        .iter()
        .filter(|item| item["providerThreadId"] == provider_thread_id)
        .filter_map(|item| ordinals.get(item["runId"].as_str()?).copied())
        .max()
        .unwrap_or(i64::MIN);
    let by_attempt: HashMap<&str, i64> = records
        .attempts
        .iter()
        .filter_map(|attempt| {
            let ordinal = *ordinals.get(attempt["runId"].as_str()?)?;
            (ordinal >= compacted_at).then_some((attempt["id"].as_str()?, ordinal))
        })
        .collect();
    let mut latest: std::collections::BTreeMap<i64, &Value> = std::collections::BTreeMap::new();
    for turn in &records.provider_turns {
        let usage = &turn["tokenUsage"];
        let Some(ordinal) = turn["runAttemptId"]
            .as_str()
            .and_then(|attempt| by_attempt.get(attempt))
        else {
            continue;
        };
        if turn["providerThreadId"] != provider_thread_id || usage.is_null() {
            continue;
        }
        let newer = latest
            .get(ordinal)
            .is_none_or(|known| usage["updatedAt"].as_str() >= known["updatedAt"].as_str());
        if newer {
            latest.insert(*ordinal, usage);
        }
    }
    latest.into_values().collect()
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Message {
    /// A bare /compact.
    Compaction,
    OtherSlash,
    Normal,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Reason {
    Command,
    Due,
    /// The copy plus what happened since can no longer stay below the compaction point.
    DoesNotFit,
}

/// `backgroundCompactionApplyReason`: why the starting run switches to the copy, or `None` for
/// later. Other slash commands never take it, and other runs only when the last run's growth would
/// pass the compaction point.
fn apply_reason(
    prepared: &Prepared,
    used_tokens_at_cut: f64,
    message: Message,
    usage: &[&Value],
    session_threshold: Option<f64>,
) -> Option<Reason> {
    if message == Message::OtherSlash {
        return None;
    }
    let used = |usage: &Value| usage["usedTokens"].as_f64().unwrap_or(0.0);
    let latest = usage.last();
    let threshold = latest
        .and_then(|usage| usage["autoCompactThreshold"].as_f64())
        .or(session_threshold);
    if let Some(after) = prepared.after_tokens {
        // Usage when the copy was started can be past a cut placed behind work still in flight.
        let at_cut = prepared.tokens_at_cut.unwrap_or(used_tokens_at_cut);
        let tail = (used(latest?) - at_cut).max(0.0);
        if after + tail >= threshold? {
            return Some(Reason::DoesNotFit);
        }
    }
    if message == Message::Compaction {
        return Some(Reason::Command);
    }
    let latest = used(latest?);
    let previous = used(usage.iter().rev().nth(1)?);
    let growth = (latest - previous).max(0.0);
    (latest + growth >= threshold?).then_some(Reason::Due)
}

pub(super) enum Applied {
    /// Nothing changed; the run starts on the session it has.
    Unused,
    /// The provider thread is on the copy: the run starts again there.
    Switched,
    /// The run ended without a provider turn, or was stopped meanwhile.
    Done,
}

/// What the starting run's thread holds that decides whether it takes the copy.
struct Situation {
    records: Records,
    compactions: Vec<Value>,
    max_ordinal: i64,
}

fn situation(
    connection: &rusqlite::Connection,
    start: &RunStartContext,
    run_id: &str,
) -> rusqlite::Result<Option<Situation>> {
    let records = Records::load(connection, &start.thread_id)?;
    let provider_thread_id = &start.provider_thread["id"];
    let waits = handoff_turn::pending_for_run(&records, &start.run, &records.provider_thread_ids)
        .iter()
        .any(|pending| !handoff::is_side_chat_context(pending) || pending["delivery"].is_null());
    let shared = records.runs.iter().any(|run| {
        run["id"] != run_id
            && run["providerThreadId"] == *provider_thread_id
            && matches!(
                run["status"].as_str(),
                Some("preparing" | "starting" | "running" | "waiting")
            )
    });
    // A delivery still pending on the source is settled by a turn on the source; moving now would
    // leave it there and send its history again.
    let native_id = &start.provider_thread["nativeThreadRef"]["nativeId"];
    let undelivered = records.handoffs.iter().any(|handoff| {
        handoff["toProviderThreadId"] == *provider_thread_id
            && handoff["delivery"]["status"] == "pending"
            && handoff["delivery"]["nativeThreadId"] == *native_id
    });
    if waits || shared || undelivered {
        return Ok(None);
    }
    let compactions = handoff_turn::payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND type = 'compaction' AND status = 'completed'",
        [&start.thread_id],
    )?;
    let max_ordinal = connection.query_row(
        "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_turn_items
         WHERE run_id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    Ok(Some(Situation {
        records,
        compactions,
        max_ordinal,
    }))
}

/// `applyPreparedCompaction`: moves the provider thread onto a compaction prepared while it
/// worked. A compaction run then ends without a provider turn; any other run starts again on the
/// compacted session.
pub(super) async fn apply(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    run_id: &str,
) -> Result<Applied, ProviderError> {
    let id = str_field(&start.provider_thread, "id").unwrap_or_default();
    let run = &start.run;
    let Some(copy) = providers
        .compactions
        .ready(id)
        .filter(|ready| ready.owner.applies())
    else {
        return Ok(Applied::Unused);
    };
    if start.native_fork.is_some()
        || run["freshContext"] == true
        || !run["restartContinuationOfRunId"].is_null()
        || manual_resume::is_resume(run, &start.attempt)
        || start.attempt["reason"] == "steering_restart"
        || start.provider_thread["status"] == "error"
    {
        return Ok(Applied::Unused);
    }
    let (context, owned_run) = (start.clone(), run_id.to_owned());
    let found = providers
        .engine()
        .read(move |connection| situation(connection, &context, &owned_run))
        .await?;
    let Some(situation) = found else {
        return Ok(Applied::Unused);
    };
    let message =
        if start.attachments.is_empty() && start.raw_text.trim().to_lowercase() == "/compact" {
            Message::Compaction
        } else if handoff::is_slash_command("user", &start.raw_text) {
            Message::OtherSlash
        } else {
            Message::Normal
        };
    let matches = matches_run(&copy.source, &start.provider_thread, run) && enabled(providers);
    let reason = if matches {
        let usage = usage_by_run(
            &situation.records,
            &situation.compactions,
            id,
            run["ordinal"].as_i64().unwrap_or(0),
        );
        let threshold = copy
            .owner
            .threshold(providers, &copy.source.native_id)
            .await;
        apply_reason(
            &copy.prepared,
            copy.source.used_tokens,
            message,
            &usage,
            threshold,
        )
    } else {
        None
    };
    // Kept for a later turn only while it still fits the session and nothing asked to compact.
    if (reason.is_none() && matches && message != Message::Compaction)
        || !providers.compactions.take(id, &copy)
    {
        return Ok(Applied::Unused);
    }
    // An interrupt drops this start; what was taken must still be written or cleaned up.
    let (providers, start, run_id) = (providers.clone(), start.clone(), run_id.to_owned());
    let applied = tokio::spawn(async move {
        let applied = match reason {
            Some(reason @ (Reason::Command | Reason::Due)) => {
                switch(&providers, &start, &run_id, &copy, reason, &situation).await
            }
            _ => Ok(Applied::Unused),
        };
        if !matches!(applied, Ok(Applied::Switched | Applied::Done)) {
            let id = str_field(&start.provider_thread, "id").unwrap_or_default();
            providers.compactions.release(id, &copy);
            copy.discard(&providers).await;
        }
        applied.unwrap_or(Applied::Done)
    });
    applied.await.map_err(|error| failed(error.to_string()))
}

/// The run was stopped before the switch could be recorded.
struct Stopped;

async fn switch(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    run_id: &str,
    copy: &Arc<Ready>,
    reason: Reason,
    situation: &Situation,
) -> Result<Applied, Stopped> {
    let applied = copy
        .owner
        .apply(providers, &start.provider_thread, copy)
        .await
        .unwrap_or_else(|error| {
            eprintln!("provider: background compaction could not be applied: {error}");
            None
        });
    let Some(mut moved) = applied else {
        return Ok(Applied::Unused);
    };
    let Some(native_id) = moved["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned)
    else {
        return Ok(Applied::Unused);
    };
    let now = crate::time::now_iso();
    let command = reason == Reason::Command;
    // Usage measured before the switch counts what the compaction removed.
    moved["contextUsage"] = Value::Null;
    moved["updatedAt"] = json!(now);
    if command {
        moved["status"] = json!("idle");
    }
    let mut events = super::prompt_commands::before_start_events(
        start,
        run_id,
        super::prompt_commands::BeforeStart {
            signal: "background-compaction",
            status: if command { "completed" } else { "starting" },
            item: json!({"type": "compaction", "title": "Context compacted",
                "driver": start.provider_thread["driver"]}),
            item_provider_thread_id: start.provider_thread["id"].clone(),
            instance_id: start.instance_id(),
            provider_thread: moved,
            max_ordinal: situation.max_ordinal,
            now: &now,
        },
    );
    // The copy holds everything the source session did, so history delivered to the source stays
    // delivered; otherwise a missed run's retry would be sent into the copy again.
    let source_id = &start.provider_thread["nativeThreadRef"]["nativeId"];
    let carried = situation
        .records
        .handoffs
        .iter()
        .filter(|handoff| {
            handoff["toProviderThreadId"] == start.provider_thread["id"]
                && !handoff["delivery"].is_null()
                && handoff["delivery"]["status"] != "pending"
                && handoff["delivery"]["nativeThreadId"] == *source_id
        })
        .map(|handoff| {
            let mut handoff = handoff.clone();
            handoff["delivery"]["nativeThreadId"] = json!(native_id);
            handoff["updatedAt"] = json!(now);
            handoff
        })
        .collect();
    events.extend(super::handoffs::handoff_events(
        start, run_id, &now, carried,
    ));
    let id = str_field(&start.provider_thread, "id").unwrap_or_default();
    if !enabled(providers) || !providers.compactions.release(id, copy) {
        return Ok(Applied::Unused);
    }
    let owned_run = run_id.to_owned();
    let attempt_id = start.attempt["id"].clone();
    let written = providers
        .engine()
        .write_if(
            move |connection| {
                let run = read_payload(
                    connection,
                    "orchestration_v2_projection_runs",
                    "run_id",
                    &owned_run,
                )?
                .unwrap_or_default();
                Ok(run["status"] == "starting" && run["activeAttemptId"] == attempt_id)
            },
            events,
        )
        .await;
    match written {
        Ok(true) if command => Ok(Applied::Done),
        Ok(true) => Ok(Applied::Switched),
        Ok(false) => Err(Stopped),
        Err(error) => {
            eprintln!("provider: background compaction could not be recorded: {error}");
            Err(Stopped)
        }
    }
}

/// `ProviderTurnStartService`: a compaction carries no inline history, so with a full summary
/// still pending the native session holds none of the conversation. `true` when the run ended;
/// `attached` is what opening the session has yet to record.
pub(super) async fn nothing_to_compact(
    providers: &Arc<Providers>,
    start: &RunStartContext,
    run_id: &str,
    attached: Option<Event>,
) -> Result<bool, ProviderError> {
    if !start.attachments.is_empty() || start.text.trim().to_lowercase() != "/compact" {
        return Ok(false);
    }
    let (context, owned_run) = (start.clone(), run_id.to_owned());
    let (pending, max_ordinal) = providers
        .engine()
        .read(move |connection| {
            let records = Records::load(connection, &context.thread_id)?;
            let native_id = &context.provider_thread["nativeThreadRef"]["nativeId"];
            let pending =
                handoff_turn::pending_for_run(&records, &context.run, &records.provider_thread_ids)
                    .iter()
                    .any(|handoff| {
                        handoff["strategy"] == "full_thread_summary"
                            && !handoff::is_side_chat_context(handoff)
                            && (native_id.is_null()
                                || handoff["delivery"]["nativeThreadId"] != *native_id
                                || handoff["delivery"]["status"] == "pending")
                    });
            let max_ordinal: i64 = connection.query_row(
                "SELECT COALESCE(MAX(ordinal), 0) FROM orchestration_v2_projection_turn_items
                 WHERE run_id = ?1",
                [&owned_run],
                |row| row.get(0),
            )?;
            Ok((pending, max_ordinal))
        })
        .await?;
    if !pending {
        return Ok(false);
    }
    let now = crate::time::now_iso();
    let mut events = Vec::from_iter(attached);
    events.extend(super::prompt_commands::before_start_events(
        start,
        run_id,
        super::prompt_commands::BeforeStart {
            signal: "empty-compaction",
            status: "failed",
            item: json!({"type": "compaction", "title": "Nothing to compact yet",
                "driver": start.provider_thread["driver"],
                "summary": "This thread's earlier conversation reaches the agent with your next message. Send a message before compacting."}),
            item_provider_thread_id: start.provider_thread["id"].clone(),
            instance_id: start.instance_id(),
            provider_thread: super::prompt_commands::at_rest(start, &now),
            max_ordinal,
            now: &now,
        },
    ));
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_takes_the_copy_only_when_it_is_due_and_fits() {
        let usage = |used: i64| json!({"usedTokens": used, "autoCompactThreshold": 100});
        let (first, second, full) = (usage(60), usage(85), usage(99));
        let copy = Prepared {
            after_tokens: Some(20.0),
            tokens_at_cut: Some(50.0),
            ..Prepared::default()
        };
        let reason = |message, usage: &[&Value]| apply_reason(&copy, 60.0, message, usage, None);
        // The last run grew by 25, so another like it would pass 100.
        assert_eq!(
            reason(Message::Normal, &[&first, &second]),
            Some(Reason::Due)
        );
        assert_eq!(reason(Message::Normal, &[&first, &first]), None);
        assert_eq!(reason(Message::Normal, &[&second]), None);
        assert_eq!(
            reason(Message::Compaction, &[&first]),
            Some(Reason::Command)
        );
        assert_eq!(reason(Message::OtherSlash, &[&first, &second]), None);
        let grown = Prepared {
            after_tokens: Some(60.0),
            ..Prepared::default()
        };
        assert_eq!(
            apply_reason(&grown, 50.0, Message::Compaction, &[&full], None),
            Some(Reason::DoesNotFit)
        );
        // Without a known compaction point the copy cannot be shown to fit.
        let unknown = json!({"usedTokens": 60});
        assert_eq!(
            apply_reason(&copy, 60.0, Message::Compaction, &[&unknown], None),
            None
        );
    }
}
