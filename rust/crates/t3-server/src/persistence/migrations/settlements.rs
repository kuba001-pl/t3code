//! Migration 66: clients of 0.0.35 to 0.0.38 settled idle threads by themselves and wrote the time
//! of the sweep instead of the thread's last activity, which this puts back.

use std::collections::BTreeMap;

use indexmap::{IndexMap, IndexSet};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::time::parse_date;

/// Only sweeps are dense: ten threads or more within two minutes.
const SWEEPS: &str = "WITH
    legacy_settlements AS (
      SELECT stream_id AS thread_id, occurred_at,
        unixepoch(occurred_at, 'subsec') AS occurred_seconds
      FROM orchestration_events
      WHERE aggregate_kind = 'thread' AND event_type = 'thread.settled'
        AND actor_kind = 'client' AND application_event_version = 1
        AND json_type(payload_json, '$.settledAt') = 'text'
        AND json_extract(payload_json, '$.settledAt') = occurred_at
        AND json_extract(metadata_json, '$.origin.appVersion')
          IN ('0.0.35', '0.0.36', '0.0.37', '0.0.38')
        AND julianday(occurred_at) < julianday('2026-09-05T00:00:00.000Z')
    ),
    ordered AS (
      SELECT thread_id, occurred_at, occurred_seconds,
        occurred_seconds - LAG(occurred_seconds) OVER (ORDER BY occurred_seconds, thread_id)
          AS gap_seconds
      FROM legacy_settlements
    ),
    clustered AS (
      SELECT thread_id, occurred_at, occurred_seconds,
        SUM(CASE WHEN gap_seconds IS NULL OR gap_seconds > 30 THEN 1 ELSE 0 END)
          OVER (ORDER BY occurred_seconds, thread_id) AS cluster_id
      FROM ordered
    ),
    burst_clusters AS (
      SELECT cluster_id, COUNT(DISTINCT thread_id) AS distinct_thread_count,
        MAX(occurred_seconds) - MIN(occurred_seconds) AS span_seconds
      FROM clustered GROUP BY cluster_id
    )
    SELECT DISTINCT clustered.thread_id, clustered.occurred_at
    FROM clustered
    JOIN burst_clusters ON burst_clusters.cluster_id = clustered.cluster_id
    WHERE burst_clusters.distinct_thread_count >= 10 AND burst_clusters.span_seconds <= 120
    ORDER BY clustered.thread_id, clustered.occurred_at";

const EVENTS: &str = "SELECT sequence, event_type, occurred_at,
      json_extract(payload_json, '$.turnId') AS turn_id,
      json_extract(payload_json, '$.createdAt') AS created_at,
      json_extract(payload_json, '$.updatedAt') AS updated_at,
      json_extract(payload_json, '$.completedAt') AS completed_at,
      json_extract(payload_json, '$.role') AS role,
      json_extract(payload_json, '$.streaming') AS streaming,
      json_extract(payload_json, '$.session.status') AS status,
      json_extract(payload_json, '$.session.activeTurnId') AS session_turn_id,
      json_extract(payload_json, '$.session.updatedAt') AS session_updated_at,
      json_extract(payload_json, '$.checkpointTurnCount') AS checkpoint,
      json_extract(payload_json, '$.turnCount') AS turn_count
    FROM orchestration_events INDEXED BY idx_orch_events_stream_sequence
    WHERE aggregate_kind = 'thread' AND stream_id = ?3
      AND application_event_version = 1 AND sequence > ?1
      AND event_type IN ('thread.created', 'thread.turn-start-requested', 'thread.session-set',
        'thread.message-sent', 'thread.turn-interrupt-requested', 'thread.turn-diff-completed',
        'thread.reverted')
    ORDER BY sequence LIMIT ?2";

struct Event {
    kind: String,
    occurred_at: String,
    turn: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    completed_at: Option<String>,
    role: Option<String>,
    streaming: Option<i64>,
    status: Option<String>,
    session_turn: Option<String>,
    session_updated_at: Option<String>,
    checkpoint: Option<i64>,
    turn_count: Option<i64>,
}

impl Event {
    fn read(row: &Row<'_>) -> rusqlite::Result<(i64, Self)> {
        let event = Self {
            kind: row.get("event_type")?,
            occurred_at: row.get("occurred_at")?,
            turn: row.get("turn_id")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
            completed_at: row.get("completed_at")?,
            role: row.get("role")?,
            streaming: row.get("streaming")?,
            status: row.get("status")?,
            session_turn: row.get("session_turn_id")?,
            session_updated_at: row.get("session_updated_at")?,
            checkpoint: row.get("checkpoint")?,
            turn_count: row.get("turn_count")?,
        };
        Ok((row.get("sequence")?, event))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Completed,
    Interrupted,
    Error,
}

#[derive(Clone, Copy)]
struct Turn {
    state: State,
    checkpoint: Option<i64>,
}

/// One sweep over a thread, and what the thread did last before it.
struct Repair {
    occurred_at: String,
    cutoff: i64,
    activity: Option<(i64, String)>,
}

/// A thread's turns, read from its old events: migration 63 dropped their table.
#[derive(Default)]
struct Turns {
    all: IndexMap<String, Turn>,
    running: IndexSet<String>,
    active: Option<String>,
    repairs: Vec<Repair>,
}

impl Turns {
    fn active_at(&mut self, at: Option<&str>) {
        let Some((at, time)) = at.and_then(|at| Some((at, parse_date(at)?))) else {
            return;
        };
        for repair in &mut self.repairs {
            let last = repair.activity.as_ref().map(|(time, _)| *time);
            if time <= repair.cutoff && last.is_none_or(|last| time > last) {
                repair.activity = Some((time, at.to_owned()));
            }
        }
    }

    fn set(&mut self, id: &str, state: State, checkpoint: Option<i64>) {
        self.all.insert(id.to_owned(), Turn { state, checkpoint });
        if state == State::Running {
            self.running.insert(id.to_owned());
        } else {
            self.running.shift_remove(id);
        }
    }

    fn end(&mut self, id: &str, state: State, at: Option<&str>) {
        let checkpoint = self.all.get(id).and_then(|turn| turn.checkpoint);
        self.set(id, state, checkpoint);
        self.active_at(at);
    }

    fn see(&mut self, event: &Event) {
        if event.kind == "thread.session-set" {
            return self.see_session(event);
        }
        if event.kind == "thread.turn-start-requested" {
            return self.active_at(event.created_at.as_deref());
        }
        if event.kind == "thread.created" {
            self.all.clear();
            self.running.clear();
            self.active = None;
            return;
        }
        if event.kind == "thread.reverted" {
            let left = event.turn_count.unwrap_or(0);
            let kept = |turn: &Turn| turn.checkpoint.is_some_and(|checkpoint| checkpoint <= left);
            self.all.retain(|_, turn| kept(turn));
            self.running.retain(|id| self.all.contains_key(id));
            return;
        }
        let Some(id) = event.turn.as_deref() else {
            return;
        };
        let turn = self.all.get(id).copied();
        let is_active = self.active.as_deref() == Some(id);
        match event.kind.as_str() {
            "thread.message-sent" if event.role.as_deref() == Some("assistant") => {
                self.active_at(event.created_at.as_deref());
                let ran = turn.is_none_or(|turn| turn.state == State::Running);
                if event.streaming == Some(0) && !is_active {
                    if ran {
                        let checkpoint = turn.and_then(|turn| turn.checkpoint);
                        self.set(id, State::Completed, checkpoint);
                        self.active_at(event.updated_at.as_deref());
                    }
                    self.running.shift_remove(id);
                } else if turn.is_none() {
                    self.set(id, State::Running, None);
                }
            }
            "thread.turn-interrupt-requested" => {
                self.active_at(event.created_at.as_deref());
                self.set(
                    id,
                    State::Interrupted,
                    turn.and_then(|turn| turn.checkpoint),
                );
            }
            "thread.turn-diff-completed" => {
                self.active_at(event.completed_at.as_deref());
                let state = match turn.map(|turn| turn.state) {
                    state if is_active => state.unwrap_or(State::Running),
                    Some(State::Interrupted) => State::Interrupted,
                    _ => State::Completed,
                };
                self.set(id, state, event.checkpoint);
            }
            _ => {}
        }
    }

    fn see_session(&mut self, event: &Event) {
        let status = event.status.as_deref().unwrap_or_default();
        self.active = (event.session_turn.clone()).filter(|_| status == "running");
        let ended_at = event.session_updated_at.as_deref();
        let ended_at = ended_at.filter(|at| parse_date(at).is_some());
        let ended_at = Some(ended_at.unwrap_or(&event.occurred_at));
        let running: Vec<String> = self.running.iter().cloned().collect();
        if let Some(active) = self.active.clone() {
            for id in running.iter().filter(|id| **id != active) {
                self.end(id, State::Completed, ended_at);
            }
            match self.all.get(&active).copied() {
                None => {
                    self.set(&active, State::Running, None);
                    self.active_at(Some(&event.occurred_at));
                }
                Some(turn) if turn.state == State::Interrupted => {
                    self.set(&active, State::Running, turn.checkpoint);
                }
                Some(_) => {}
            }
            return;
        }
        let state = match status {
            "error" => State::Error,
            "interrupted" | "stopped" => State::Interrupted,
            "idle" | "ready" => State::Completed,
            _ => return,
        };
        for id in running {
            self.end(&id, state, ended_at);
        }
    }
}

pub(super) fn repair(connection: &Connection) -> rusqlite::Result<()> {
    let sweeps: Vec<(String, String)> = connection
        .prepare(SWEEPS)?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut threads: BTreeMap<String, Turns> = BTreeMap::new();
    for (thread, occurred_at) in sweeps {
        threads.entry(thread).or_default().repairs.push(Repair {
            cutoff: parse_date(&occurred_at).unwrap_or(i64::MIN),
            occurred_at,
            activity: None,
        });
    }
    for (thread, mut turns) in threads {
        for index in 0..turns.repairs.len() {
            let said: Option<String> = connection
                .query_row(
                    "SELECT created_at FROM projection_thread_messages
                     WHERE thread_id = ?1 AND role = 'user'
                       AND julianday(created_at) <= julianday(?2)
                     ORDER BY julianday(created_at) DESC LIMIT 1",
                    [&thread, &turns.repairs[index].occurred_at],
                    |row| row.get(0),
                )
                .optional()?;
            turns.active_at(said.as_deref());
        }
        let mut after = 0;
        loop {
            let events: Vec<(i64, Event)> = connection
                .prepare_cached(EVENTS)?
                .query_map(params![after, PAGE, thread], Event::read)?
                .collect::<rusqlite::Result<_>>()?;
            for (sequence, event) in &events {
                turns.see(event);
                after = *sequence;
            }
            if (events.len() as i64) < PAGE {
                break;
            }
        }
        for repair in turns.repairs {
            let activity = repair.activity.map(|(_, at)| at);
            let values = params![thread, activity, repair.occurred_at];
            connection.execute(
                "UPDATE projection_threads SET settled_at = COALESCE(?2, created_at)
                 WHERE thread_id = ?1 AND settled_override = 'settled' AND settled_at = ?3",
                values,
            )?;
            connection.execute(
                "UPDATE orchestration_v2_projection_threads
                 SET payload_json = json_set(payload_json, '$.settledAt',
                   COALESCE(?2, json_extract(payload_json, '$.createdAt')))
                 WHERE thread_id = ?1
                   AND json_extract(payload_json, '$.settledOverride') = 'settled'
                   AND json_extract(payload_json, '$.settledAt') = ?3",
                values,
            )?;
            connection.execute(
                "UPDATE orchestration_events
                 SET payload_json = json_set(payload_json, '$.settledAt',
                   COALESCE(?2, json_extract(payload_json, '$.createdAt'),
                     json_extract(payload_json, '$.settledAt')))
                 WHERE aggregate_kind = 'thread' AND stream_id = ?1
                   AND application_event_version = 2
                   AND json_extract(payload_json, '$.settledOverride') = 'settled'
                   AND json_extract(payload_json, '$.settledAt') = ?3",
                values,
            )?;
        }
    }
    Ok(())
}

const PAGE: i64 = 500;
