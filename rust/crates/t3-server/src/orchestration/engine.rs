//! The orchestration write path: commits through [`super::sink`] in commit order, publishes what
//! committed to live subscribers, and wakes the effect worker.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use serde_json::Value;
use tokio::sync::{Notify, broadcast};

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
    thread_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub work: Notify,
}

impl Engine {
    pub fn new(db: Arc<Db>, config: ServerConfig) -> Self {
        Self {
            db,
            config,
            lane: tokio::sync::Mutex::new(()),
            hub: broadcast::channel(4096).0,
            thread_locks: Mutex::default(),
            work: Notify::new(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Published>> {
        self.hub.subscribe()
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
                if let Some(first) = stored.first() {
                    let thread_id = first.event.thread_id.clone();
                    let _ = self.hub.send(Arc::new(Published::Thread {
                        thread_id,
                        events: stored,
                    }));
                }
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
        if events.is_empty() && effects.is_empty() {
            return Ok(());
        }
        let _lane = self.lane.lock().await;
        let db = self.db.clone();
        let has_effects = !effects.is_empty();
        let outcome = tokio::task::spawn_blocking(move || {
            db.write(|connection| {
                sink::commit(connection, None, events, &effects).map_err(|error| match error {
                    SinkError::Sqlite(error) => error,
                    SinkError::Conflict(message) => {
                        rusqlite::Error::ToSqlConversionFailure(message.into())
                    }
                })
            })
        })
        .await
        .expect("database task panicked")?;
        if let Outcome::Committed(stored) = outcome
            && let Some(first) = stored.first()
        {
            let thread_id = first.event.thread_id.clone();
            let _ = self.hub.send(Arc::new(Published::Thread {
                thread_id,
                events: stored,
            }));
        }
        if has_effects {
            self.work.notify_one();
        }
        Ok(())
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
            let _ = self.hub.send(Arc::new(published));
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
    match decide(connection) {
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
