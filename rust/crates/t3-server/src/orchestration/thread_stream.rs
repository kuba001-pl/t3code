//! The owner's thread subscription (`subscribeOrchestrationV2Thread`, `ThreadStream.ts`): a
//! snapshot, or the events since the client's cursor, then live events. Everything a subscriber
//! is sent passes one [`Pipeline`], which must see it all to know what the client already holds.

use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{Instant, sleep_until};

use super::engine::Published;
use super::live::{self, Chunks};
use super::text_deltas::Encoder;
use super::thread::{
    Bodies, Sketch, ThreadReadError, ThreadSnapshot, read_thread_sketch, read_thread_snapshot,
};
use super::wire_compact::{BodyDeduper, compact_projection, compact_stream_item};
use crate::guest::coalesce::{Coalescer, Offer, WINDOW};
use crate::guest::compact::{Compactions, bounded_snapshot, dedupe_bodies, encode_id_table};
use crate::guest::folding::{Fold, FoldFacts};
use crate::guest::paging::{Window, bounded_projection, snapshot_window};

/// `THREAD_RESUME_MAX_REPLAY_EVENTS`; past any of these limits a snapshot is cheaper.
const MAX_REPLAY_EVENTS: usize = 128;
const MAX_REPLAY_BYTES: usize = 1_048_576;

/// The opt-ins of `orchestration.subscribeThread`.
#[derive(Clone, Copy)]
pub struct Options {
    after: Option<i64>,
    completion_marker: bool,
    bounded: bool,
    fold: Option<Fold>,
    prune_messages: bool,
    text_deltas: bool,
    compactions: Compactions,
}

impl Options {
    pub fn of(payload: &Value) -> Self {
        let accepts = |key: &str| payload[key] == true;
        Self {
            after: payload["afterSequence"].as_i64(),
            completion_marker: accepts("requestCompletionMarker"),
            bounded: accepts("acceptBoundedSnapshot"),
            fold: match (
                accepts("acceptDeferredWork"),
                accepts("acceptDeferredTurns"),
            ) {
                (true, true) => Some(Fold::Turn),
                (true, false) => Some(Fold::Work),
                (false, _) => None,
            },
            prune_messages: accepts("acceptPrunedOffWindowMessages"),
            text_deltas: accepts("acceptTextDeltas"),
            compactions: Compactions {
                bodies: accepts("acceptCompactItemBodies"),
                dedupe: accepts("acceptDedupedBodies"),
                turn_items: accepts("acceptCompactTurnItems"),
                ids: accepts("acceptCompactIds"),
            },
        }
    }
}

/// What a subscription opens with, and the sequence its live events follow.
pub struct Opening {
    items: Vec<Value>,
    sequence: i64,
}

pub fn read_opening(
    connection: &Connection,
    thread_id: &str,
    options: Options,
) -> Result<Opening, ThreadReadError> {
    if let Some(after) = options.after
        && let Some(replay) = read_replay(connection, thread_id, after)?
    {
        return Ok(replay);
    }
    let (sequence, item) = if options.bounded {
        let window = Window::owner(options.prune_messages);
        let snapshot = read_window(connection, thread_id, window, options.fold)?;
        let sequence = snapshot.snapshot_sequence;
        let bounded = bounded_projection(snapshot.projection, sequence, options.prune_messages);
        let item = bounded_snapshot(bounded, sequence, options.compactions);
        (sequence, item)
    } else {
        let mut snapshot = read_thread_snapshot(connection, thread_id)?;
        let sequence = snapshot.snapshot_sequence;
        if options.compactions.bodies {
            compact_projection(&mut snapshot.projection);
        }
        if options.compactions.dedupe {
            dedupe_bodies(&mut snapshot.projection);
        }
        let mut item = json!({
            "kind": "snapshot",
            "snapshotSequence": sequence,
            "projection": null,
        });
        item["projection"] = snapshot.projection;
        (sequence, item)
    };
    Ok(Opening {
        items: vec![item],
        sequence,
    })
}

/// A thread's snapshot cut to `window`, with the completed work of long turns folded if asked.
pub fn read_window(
    connection: &Connection,
    thread_id: &str,
    window: Window,
    fold: Option<Fold>,
) -> Result<ThreadSnapshot, ThreadReadError> {
    let sketch = Sketch {
        window: Some(window),
        fold,
    };
    let mut snapshot = read_thread_sketch(connection, thread_id, sketch)?;
    let projection = &mut snapshot.projection;
    let presented = super::shell::presented_run(connection, thread_id)?;
    let facts = match fold {
        Some(_) => FoldFacts::of_timeline(connection, projection, snapshot.floor)?,
        None => FoldFacts::default(),
    };
    let fold = fold.map(|fold| (fold, &facts));
    let bodies = Bodies::new(connection);
    snapshot_window(projection, presented.as_deref(), window, fold, &bodies);
    bodies.finish()?;
    Ok(snapshot)
}

/// Compaction stores a repeated prompt as the sequence of the event that still has it
/// (`restoredPayloadJson`).
pub(super) const RESTORED_PAYLOAD: &str = "CASE
    WHEN event.event_type IN ('subagent.updated', 'turn-item.updated')
      AND json_type(event.payload_json, '$.promptSequence') = 'integer'
    THEN json_set(json_remove(event.payload_json, '$.promptSequence'), '$.prompt',
      (SELECT json_extract(anchor.payload_json, '$.prompt') FROM orchestration_events AS anchor
       WHERE anchor.sequence = json_extract(event.payload_json, '$.promptSequence')))
    ELSE event.payload_json END";

/// The thread's events after `after`, or `None` when the client needs a snapshot: its cursor is
/// ahead of the thread or older than the pruned history, it missed too much, or the thread was
/// created again.
fn read_replay(
    connection: &Connection,
    thread_id: &str,
    after: i64,
) -> Result<Option<Opening>, ThreadReadError> {
    let head: i64 = connection.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
           INDEXED BY idx_orchestration_events_agent_stream_sequence
         WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1",
        [thread_id],
        |row| row.get(0),
    )?;
    let pruned = connection
        .query_row(
            "SELECT last_sequence FROM orchestration_v2_projection_metadata
             WHERE projection_name = ?1",
            [super::maintenance::PRUNED_THROUGH],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    // An idle thread's cursor is its own head: nothing was missed, whatever was pruned.
    if after > head || (after < head && after < pruned) {
        return Ok(None);
    }
    let mut statement = connection.prepare_cached(&format!(
        "SELECT event.sequence, event.event_id, event.event_type, event.occurred_at,
           {RESTORED_PAYLOAD}, event.metadata_json
         FROM orchestration_events AS event
           INDEXED BY idx_orchestration_events_agent_stream_sequence
         WHERE event.aggregate_kind = 'thread' AND event.stream_id = ?1
           AND event.application_event_version = 2 AND event.sequence > ?2
         ORDER BY event.sequence ASC LIMIT {}",
        MAX_REPLAY_EVENTS + 1
    ))?;
    let mut rows = statement.query(params![thread_id, after])?;
    let mut items = Vec::new();
    let (mut count, mut stored_bytes) = (0, 0);
    while let Some(row) = rows.next()? {
        let kind: String = row.get(2)?;
        let payload: String = row.get(4)?;
        count += 1;
        stored_bytes += payload.len();
        if count > MAX_REPLAY_EVENTS || stored_bytes > MAX_REPLAY_BYTES {
            return Ok(None);
        }
        // A deleted thread keeps its creation event, and has no snapshot to send instead.
        if kind == "thread.created"
            && super::shell::read_thread_shell(connection, thread_id)?.is_some()
        {
            return Ok(None);
        }
        if !is_known_event(&kind) {
            continue;
        }
        if kind == "thread.deleted" {
            items.clear();
        }
        let mut event = Map::new();
        event.insert("id".into(), json!(row.get::<_, String>(1)?));
        event.insert("threadId".into(), json!(thread_id));
        let metadata = super::parse_payload(&row.get::<_, String>(5)?)?;
        for key in [
            "runId",
            "nodeId",
            "driver",
            "providerInstanceId",
            "rawEventId",
            "cleanup",
        ] {
            if let Some(value) = metadata.get(key) {
                event.insert(key.into(), value.clone());
            }
        }
        event.insert("occurredAt".into(), json!(row.get::<_, String>(3)?));
        event.insert("type".into(), json!(kind));
        let payload = super::parse_payload(&payload)?;
        event.insert(
            "payload".into(),
            live::wire_payload(&kind, &payload).unwrap_or(payload),
        );
        items.push(json!({"kind": "event", "sequence": row.get::<_, i64>(0)?, "event": event}));
    }
    let items = replaced_updates(items);
    let bytes: usize = items.iter().map(|item| item.to_string().len()).sum();
    Ok((bytes <= MAX_REPLAY_BYTES).then_some(Opening {
        items,
        sequence: head,
    }))
}

/// `coalesceLiveUpdatedEvents`: the replay without streaming updates a later one replaces.
fn replaced_updates(items: Vec<Value>) -> Vec<Value> {
    let mut coalescer = Coalescer::default();
    let mut out = Vec::new();
    for item in items {
        if let Offer::Flush(ready) = coalescer.offer(item) {
            out.extend(ready);
        }
    }
    out.extend(coalescer.take());
    out
}

/// `isKnownOrchestrationV2EventType`: a downgrade can leave rows this version cannot read.
pub(super) fn is_known_event(kind: &str) -> bool {
    matches!(
        kind,
        "thread.created"
            | "thread.archived"
            | "thread.unarchived"
            | "thread.deleted"
            | "thread.settled"
            | "thread.unsettled"
            | "thread.snoozed"
            | "thread.unsnoozed"
            | "thread.pinned"
            | "thread.auto-settle-set"
            | "thread.unpinned"
            | "thread.pin-reordered"
            | "thread.active-reordered"
            | "thread.tags-updated"
            | "thread.tool-overrides-updated"
            | "thread.visited"
            | "thread.marked-unread"
            | "thread.metadata-updated"
            | "thread.pull-request-synced"
            | "thread.issue-synced"
            | "thread.runtime-mode-updated"
            | "thread.interaction-mode-updated"
            | "thread.model-selection-updated"
            | "thread.provider-switched"
            | "thread.guest-share-updated"
            | "thread.pull-request-link-updated"
            | "thread.visit-recorded"
            | "run.created"
            | "run.updated"
            | "run.background-work-cancelled"
            | "run.output-submitted"
            | "run-attempt.created"
            | "run-attempt.updated"
            | "node.updated"
            | "subagent.updated"
            | "provider-session.attached"
            | "provider-session.updated"
            | "provider-session.detached"
            | "provider-thread.updated"
            | "provider-turn.updated"
            | "runtime-request.updated"
            | "message.updated"
            | "turn-item.updated"
            | "plan.updated"
            | "checkpoint-scope.created"
            | "checkpoint.captured"
            | "checkpoint.rollback-requested"
            | "context-handoff.updated"
            | "context-transfer.created"
            | "context-transfer.updated"
    )
}

/// The opt-in encodings, in Node's order: a settling item's last delta is matched against its
/// full text, so bodies are compacted after deltas, and ids are interned last.
struct Pipeline {
    deltas: Option<Encoder>,
    compact_bodies: bool,
    deduper: Option<BodyDeduper>,
}

impl Pipeline {
    fn encode(&mut self, items: Vec<Value>) -> Vec<Value> {
        let mut items = match &mut self.deltas {
            Some(deltas) => deltas.encode(items),
            None => items,
        };
        for item in &mut items {
            if self.compact_bodies {
                compact_stream_item(item);
            }
            if let Some(deduper) = &mut self.deduper {
                deduper.apply(item);
            }
            if item["idTable"] == true {
                *item = encode_id_table(item.take(), Some("projection"));
            }
        }
        items
    }
}

/// The opening chunk and the live tail. `published` must be subscribed before the opening is read.
pub fn stream(
    opening: Opening,
    published: broadcast::Receiver<Arc<Published>>,
    thread_id: String,
    options: Options,
) -> (Vec<Value>, Chunks) {
    let mut pipeline = Pipeline {
        deltas: options.text_deltas.then(Encoder::default),
        compact_bodies: options.compactions.bodies,
        deduper: options.compactions.dedupe.then(BodyDeduper::default),
    };
    let mut live = live::thread(published, thread_id, opening.sequence);
    let mut items = opening.items;
    if options.completion_marker {
        items.push(json!({"kind": "synchronized"}));
    }
    let first = pipeline.encode(items);
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut coalescer = Coalescer::default();
        let mut window: Option<Instant> = None;
        loop {
            let mut ready = Vec::new();
            tokio::select! {
                batch = live.recv() => {
                    let Some(batch) = batch else { break };
                    for item in batch {
                        match coalescer.offer(item) {
                            Offer::Held(true) => window = Some(Instant::now() + WINDOW),
                            Offer::Held(false) => {}
                            Offer::Flush(items) => {
                                window = None;
                                ready.extend(items);
                            }
                        }
                    }
                }
                () = async { sleep_until(window.unwrap_or_else(Instant::now)).await }, if window.is_some() => {
                    window = None;
                    ready = coalescer.take();
                }
                () = tx.closed() => break,
            }
            if !ready.is_empty() && tx.send(pipeline.encode(ready)).is_err() {
                break;
            }
        }
    });
    (first, rx)
}
