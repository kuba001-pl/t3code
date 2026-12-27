//! The orchestration write path: commits through [`super::sink`] in commit order, publishes what
//! committed to live subscribers, and wakes the effect worker.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use serde_json::Value;
use tokio::sync::{Notify, broadcast};

use super::shell_changes::ChangeLog;
use super::sink::{self, CommandMeta, Effect, Event, Outcome, SinkError, Stored};
use crate::config::ServerConfig;
use crate::persistence::Db;

/// What one commit changed, as live subscribers see it.
#[derive(Debug)]
pub enum Published {
    Thread {
        thread_id: String,
        events: Vec<Stored>,
    },
    Project {
        sequence: i64,
        project_id: String,
    },
}

/// A decided command: the events and effects to commit with its receipt.
#[derive(Default)]
pub struct Plan {
    pub events: Vec<Event>,
    pub effects: Vec<Effect>,
}

impl Plan {
    /// Adds a message decided in the same commit. It was decided from `before`, the stored
    /// thread, so its thread changes apply on top of this plan's.
    pub fn append_over(&mut self, message: Plan, before: &Value) {
        let updated = self
            .events
            .iter()
            .rev()
            .find(|event| event.kind.starts_with("thread.") && event.payload["id"] == before["id"])
            .map(|event| event.payload.clone());
        for mut event in message.events {
            if let Some(updated) = &updated
                && event.kind.starts_with("thread.")
                && event.payload["id"] == before["id"]
                && let Some(fields) = event.payload.as_object()
            {
                let mut merged = updated.clone();
                for (key, value) in fields {
                    if before.get(key) != Some(value) {
                        merged[key] = value.clone();
                    }
                }
                event.payload = merged;
            }
            self.events.push(event);
        }
        self.effects.extend(message.effects);
    }
}

/// A command the decider refused; recorded as a rejected receipt so a retry fails the same way.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct Refusal(pub String);

#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error("{0}")]
    Storage(String),
    /// The payload does not decode as the command's schema.
    #[error("{0}")]
    Invalid(String),
}

impl From<SinkError> for CommitError {
    fn from(error: SinkError) -> Self {
        match error {
            SinkError::Conflict(message) => Self::Refused(Refusal(message)),
            SinkError::Sqlite(error) => Self::Storage(error.to_string()),
        }
    }
}

impl From<rusqlite::Error> for CommitError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.to_string())
    }
}

pub struct OwnedCommand {
    pub command_id: String,
    pub command_type: String,
    pub thread_id: String,
}

pub struct Engine {
    pub db: Arc<Db>,
    pub config: ServerConfig,
    /// Commits publish in commit order; clients drop sequences that arrive out of order.
    lane: tokio::sync::Mutex<()>,
    hub: broadcast::Sender<Arc<Published>>,
    /// Recorded before publishing, so no cursor a subscriber reaches is past its head.
    pub changes: Mutex<ChangeLog>,
    thread_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub work: Notify,
    /// Set when the server begins to stop: the effect worker claims nothing more, so effects
    /// written for the next start (restart continuations) wait for it.
    pub stopping: std::sync::atomic::AtomicBool,
    pub(super) transcripts: super::legacy_import::Transcripts,
    /// Runs a force stop ended: their turns write nothing more ([`Engine::cut_run`]).
    cut_runs: Mutex<HashSet<String>>,
}

impl Engine {
    pub fn new(db: Arc<Db>, config: ServerConfig) -> Self {
        Self {
            db,
            config,
            lane: tokio::sync::Mutex::new(()),
            hub: broadcast::channel(4096).0,
            changes: Mutex::default(),
            thread_locks: Mutex::default(),
            work: Notify::new(),
            stopping: std::sync::atomic::AtomicBool::new(false),
            transcripts: Default::default(),
            cut_runs: Mutex::default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Published>> {
        self.hub.subscribe()
    }

    /// The run ends by force: the session that still runs it goes away, and what its turn writes
    /// from here on is dropped.
    pub fn cut_run(&self, run_id: &str) {
        self.cuts().insert(run_id.to_owned());
    }

    pub fn is_cut(&self, run_id: &str) -> bool {
        self.cuts().contains(run_id)
    }

    fn cuts(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.cut_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Serializes multi-step work on one thread (launch, run start, command decisions).
    pub fn thread_lock(&self, thread_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.thread_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(thread_id.to_owned())
            .or_default()
            .clone()
    }

    pub async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.read(read))
            .await
            .expect("database task panicked")
    }

    /// Decides and commits a command in one write transaction. A command id that already has a
    /// receipt replays its result sequence without deciding again.
    pub async fn command(
        &self,
        command: OwnedCommand,
        decide: impl FnOnce(&Connection) -> Result<Plan, Refusal> + Send + 'static,
    ) -> Result<i64, CommitError> {
        let _lane = self.lane.lock().await;
        let db = self.db.clone();
        let (outcome, has_effects) = tokio::task::spawn_blocking(move || {
            db.write(|connection| {
                let meta = CommandMeta {
                    command_id: &command.command_id,
                    command_type: &command.command_type,
                    thread_id: &command.thread_id,
                    accepted_at: &crate::time::now_iso(),
                };
                commit_command(connection, &meta, decide)
            })
        })
        .await
        .expect("database task panicked")??;
        let sequence = match outcome {
            Outcome::Replayed(sequence) => sequence,
            Outcome::Committed(stored) => {
                let sequence = stored.last().map_or(0, |s| s.sequence);
                self.publish(stored);
                sequence
            }
        };
        if has_effects {
            self.work.notify_one();
        }
        Ok(sequence.max(0))
    }

    /// `EventSink.write`: provider and worker events without a receipt.
    pub async fn write(&self, events: Vec<Event>, effects: Vec<Effect>) -> Result<(), CommitError> {
        self.write_events(events, effects, false).await
    }

    /// `EventSink.writeIfProviderThreadOwner`: what an ended turn still reports. Its provider
    /// thread row is dropped once a later run took the thread over.
    pub async fn write_owned(&self, events: Vec<Event>) -> Result<(), CommitError> {
        self.write_events(events, Vec::new(), true).await
    }

    async fn write_events(
        &self,
        mut events: Vec<Event>,
        effects: Vec<Effect>,
        owned: bool,
    ) -> Result<(), CommitError> {
        if events.is_empty() && effects.is_empty() {
            return Ok(());
        }
        self.write_decided(move |connection| {
            if let Some(run) = sink::restarted_run(connection, &events)
                .map_err(|error| Refusal(error.to_string()))?
            {
                return Err(Refusal(format!("Run {run} has already ended.")));
            }
            if owned {
                events.retain(|event| {
                    event.kind != "provider-thread.updated"
                        || !sink::taken_over(connection, &event.payload)
                });
            }
            Ok((events, effects))
        })
        .await
    }

    /// Writes what `decide` makes of the stored state, in the same transaction.
    pub async fn write_decided(
        &self,
        decide: impl FnOnce(&Connection) -> Result<(Vec<Event>, Vec<Effect>), Refusal> + Send + 'static,
    ) -> Result<(), CommitError> {
        let _lane = self.lane.lock().await;
        let db = self.db.clone();
        let (outcome, has_effects) = tokio::task::spawn_blocking(move || {
            db.write(|connection| {
                let conflict =
                    |message: String| rusqlite::Error::ToSqlConversionFailure(message.into());
                let (events, effects) =
                    decide(connection).map_err(|refusal| conflict(refusal.0))?;
                let outcome = sink::commit(connection, None, events, &effects).map_err(
                    |error| match error {
                        SinkError::Sqlite(error) => error,
                        SinkError::Conflict(message) => conflict(message),
                    },
                )?;
                Ok((outcome, !effects.is_empty()))
            })
        })
        .await
        .expect("database task panicked")?;
        if let Outcome::Committed(stored) = outcome {
            self.publish(stored);
        }
        if has_effects {
            self.work.notify_one();
        }
        Ok(())
    }

    /// Writes `events` when `allowed` holds in the same transaction, and says whether it did.
    pub async fn write_if(
        &self,
        allowed: impl FnOnce(&Connection) -> rusqlite::Result<bool> + Send + 'static,
        events: Vec<Event>,
    ) -> Result<bool, CommitError> {
        let _lane = self.lane.lock().await;
        let db = self.db.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            db.write(|connection| {
                if !allowed(connection)? {
                    return Ok(None);
                }
                sink::commit(connection, None, events, &[])
                    .map(Some)
                    .map_err(|error| match error {
                        SinkError::Sqlite(error) => error,
                        SinkError::Conflict(message) => {
                            rusqlite::Error::ToSqlConversionFailure(message.into())
                        }
                    })
            })
        })
        .await
        .expect("database task panicked")?;
        let written = outcome.is_some();
        if let Some(Outcome::Committed(stored)) = outcome {
            self.publish(stored);
        }
        Ok(written)
    }

    /// Publishes a commit to each event's own thread, in commit order: consecutive events of one
    /// thread share a batch, so every thread's subscribers see their events in sequence and the
    /// batches' sequences keep rising for streams that follow every thread.
    fn publish(&self, stored: Vec<Stored>) {
        for (thread_id, events) in thread_batches(stored) {
            self.announce(Published::Thread { thread_id, events });
        }
    }

    fn announce(&self, message: Published) {
        self.changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(&message);
        let _ = self.hub.send(Arc::new(message));
    }

    /// Runs a write that publishes itself (project commits).
    pub async fn write_raw<T: Send + 'static>(
        &self,
        write: impl FnOnce(&Connection) -> rusqlite::Result<(T, Option<Published>)> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let _lane = self.lane.lock().await;
        let db = self.db.clone();
        let (value, published) = tokio::task::spawn_blocking(move || db.write(write))
            .await
            .expect("database task panicked")?;
        if let Some(published) = published {
            self.announce(published);
        }
        Ok(value)
    }
}

/// The outcome and whether effects were enqueued. Storage errors abort the transaction;
/// refusals commit a rejected receipt.
fn commit_command(
    connection: &Connection,
    meta: &CommandMeta<'_>,
    decide: impl FnOnce(&Connection) -> Result<Plan, Refusal>,
) -> rusqlite::Result<Result<(Outcome, bool), Refusal>> {
    let conflict = |error: SinkError| match error {
        SinkError::Conflict(message) => Ok(Err(Refusal(message))),
        SinkError::Sqlite(error) => Err(error),
    };
    match sink::existing_receipt(connection, meta) {
        Ok(Some(sequence)) => return Ok(Ok((Outcome::Replayed(sequence), false))),
        Ok(None) => {}
        Err(error) => return conflict(error),
    }
    match decide(connection).and_then(|plan| refuse_above_ceiling(connection, plan)) {
        Ok(plan) => {
            let has_effects = !plan.effects.is_empty();
            match sink::commit(connection, Some(meta), plan.events, &plan.effects) {
                Ok(outcome) => Ok(Ok((outcome, has_effects))),
                Err(error) => conflict(error),
            }
        }
        Err(refusal) => {
            let sequence = sink::latest_thread_sequence(connection, meta.thread_id)?;
            connection.execute(
                "INSERT INTO orchestration_command_receipts (command_id, aggregate_kind,
                   aggregate_id, command_type, accepted_at, result_sequence, status, error)
                 VALUES (?1, 'thread', ?2, ?3, ?4, ?5, 'rejected', ?6)
                 ON CONFLICT(command_id) DO NOTHING",
                rusqlite::params![
                    meta.command_id,
                    meta.thread_id,
                    meta.command_type,
                    meta.accepted_at,
                    sequence,
                    refusal.0
                ],
            )?;
            Ok(Err(refusal))
        }
    }
}

/// `refuseAboveRuntimeModeCeiling`: what a planned command would do above the administrator's
/// `limits.maxRuntimeMode`, judged by its events, so every command that creates a thread, switches
/// its mode, or starts a turn is covered. Lowering a mode, and commands that start no work, stay
/// open on a thread above the ceiling: they are how its user gets back under.
fn refuse_above_ceiling(connection: &Connection, plan: Plan) -> Result<Plan, Refusal> {
    let Some((organization, ceiling)) = crate::host::managed_policy::runtime_mode_ceiling() else {
        return Ok(plan);
    };
    let above = |mode: &str| crate::mcp::tools::access::runtime_mode_above(mode, ceiling);
    let limit = crate::host::managed_policy::ceiling_message(organization, ceiling);
    let mut planned: HashMap<String, String> = HashMap::new();
    for event in &plan.events {
        match event.kind {
            "thread.created" | "thread.runtime-mode-updated" => {
                let mode = event.payload["runtimeMode"].as_str().unwrap_or_default();
                planned.insert(event.thread_id.clone(), mode.to_owned());
                if above(mode) {
                    return Err(Refusal(limit));
                }
            }
            "run.created" | "run-attempt.created" => {
                let mode = match planned.get(&event.thread_id) {
                    Some(mode) => Some(mode.clone()),
                    None => sink::read_payload(
                        connection,
                        "orchestration_v2_projection_threads",
                        "thread_id",
                        &event.thread_id,
                    )
                    .ok()
                    .flatten()
                    .and_then(|thread| thread["runtimeMode"].as_str().map(str::to_owned)),
                };
                if mode.as_deref().is_some_and(above) {
                    return Err(Refusal(format!(
                        "{limit} Switch this thread's mode to continue."
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(plan)
}

/// A projection row's payload, or a refusal naming what is missing.
pub fn require(
    connection: &Connection,
    table: &str,
    id_column: &str,
    id: &str,
    what: &str,
) -> Result<Value, Refusal> {
    sink::read_payload(connection, table, id_column, id)
        .map_err(|error| Refusal(error.to_string()))?
        .ok_or_else(|| Refusal(format!("{what} {id} was not found.")))
}

/// Splits committed events into consecutive runs of one thread, in commit order.
fn thread_batches(stored: Vec<Stored>) -> Vec<(String, Vec<Stored>)> {
    let mut batches: Vec<(String, Vec<Stored>)> = Vec::new();
    for item in stored {
        match batches.last_mut() {
            Some((thread_id, events)) if *thread_id == item.event.thread_id => events.push(item),
            _ => batches.push((item.event.thread_id.clone(), vec![item])),
        }
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_mixed_commit_reaches_each_threads_subscribers_in_order() {
        let dir = std::env::temp_dir().join(format!("t3-engine-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(Db::open(&dir.join("statev2.sqlite")).unwrap());
        let config = ServerConfig::resolve(crate::config::ServeFlags {
            base_dir: Some(dir.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .unwrap();
        let engine = Engine::new(db, config);
        let mut published = engine.subscribe();
        let event = |thread: &str, n: i64| {
            Event::new(
                thread,
                "checkpoint.rollback-requested",
                "2026-01-01T00:00:00.000Z",
                json!({"n": n}),
            )
        };
        engine
            .write(
                vec![
                    event("t1", 1),
                    event("t2", 2),
                    event("t2", 3),
                    event("t1", 4),
                ],
                Vec::new(),
            )
            .await
            .unwrap();
        let mut received = Vec::new();
        while let Ok(message) = published.try_recv() {
            if let Published::Thread { thread_id, events } = message.as_ref() {
                let ns: Vec<i64> = events
                    .iter()
                    .map(|stored| {
                        assert_eq!(stored.event.thread_id, *thread_id);
                        stored.event.payload["n"].as_i64().unwrap()
                    })
                    .collect();
                let sequences: Vec<i64> = events.iter().map(|stored| stored.sequence).collect();
                received.push((thread_id.clone(), ns, sequences));
            }
        }
        let shape: Vec<(String, Vec<i64>)> = received
            .iter()
            .map(|(thread, ns, _)| (thread.clone(), ns.clone()))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("t1".to_owned(), vec![1]),
                ("t2".to_owned(), vec![2, 3]),
                ("t1".to_owned(), vec![4]),
            ]
        );
        let sequences: Vec<i64> = received.iter().flat_map(|(_, _, s)| s.clone()).collect();
        assert!(sequences.windows(2).all(|pair| pair[0] < pair[1]));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
