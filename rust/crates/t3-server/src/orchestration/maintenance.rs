//! `ProjectionMaintenance`: deletes events the projections already cover once they are older than
//! the retained history, and the conversations of deleted threads. Work goes in small pages, each
//! its own transaction, with a rest between them the caller decides.
//!
//! No client of this server replays from a cursor: every subscription starts with a snapshot. The
//! pruned boundary is still published first, because the TypeScript server reads the same database.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::json;

use crate::persistence::Db;
use crate::time::{format_iso, now_iso, now_ms, parse_iso};

/// Older cursors resync from a snapshot.
const RETAINED_HISTORY_MS: i64 = 24 * 60 * 60 * 1_000;
const PAGE_SIZE: usize = 50;
const REFERENCE_SCAN_WINDOW: i64 = 1_000;
/// Bounds how long one purge statement holds the writer.
const PURGE_BATCH_SIZE: usize = 50;
const PRUNE_MARK: &str = "event-log-prune-mark";
pub(super) const PRUNED_THROUGH: &str = "event-log-pruned-through";
/// Only the v2 migration made legacy receipts, so every later receipt has a higher rowid. This
/// holds the newest legacy thread receipt a pass left, and later passes read no further.
const LEGACY_RECEIPTS_THROUGH: &str = "legacy-receipts-through";

/// Titles default to the first message, so a tombstone cannot keep the real one.
pub const DELETED_THREAD_TITLE: &str = "Deleted thread";

/// Every `thread_id` table that holds conversation text. The thread row stays as the tombstone,
/// and the metadata storage cleanup and usage history still read stays with it.
const DELETED_THREAD_CONTENT_TABLES: [&str; 11] = [
    "orchestration_v2_turn_item_positions",
    "orchestration_v2_projection_turn_items",
    "orchestration_v2_projection_messages",
    "orchestration_v2_projection_nodes",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_context_handoffs",
    "orchestration_v2_projection_runtime_requests",
    "orchestration_v2_projection_plans",
    "mcp_app_model_context",
    "projection_thread_messages",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub events: usize,
    pub receipts: usize,
    pub purged: usize,
}

fn integers(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> rusqlite::Result<Vec<i64>> {
    connection
        .prepare_cached(sql)?
        .query_map(parameters, |row| row.get(0))?
        .collect()
}

fn write_mark(
    connection: &Connection,
    name: &str,
    sequence: i64,
    at: &str,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO orchestration_v2_projection_metadata
           (projection_name, schema_version, last_sequence, updated_at)
         VALUES (?1, 2, ?2, ?3)
         ON CONFLICT(projection_name) DO UPDATE SET
           last_sequence = excluded.last_sequence, updated_at = excluded.updated_at",
        params![name, sequence, at],
    )?;
    Ok(())
}

fn read_mark(connection: &Connection, name: &str) -> rusqlite::Result<Option<(i64, String)>> {
    connection
        .query_row(
            "SELECT last_sequence, updated_at FROM orchestration_v2_projection_metadata
             WHERE projection_name = ?1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
}

/// `pruneEventStore`. A pass prunes through the mark the previous pass left once that mark is a
/// day old, so at least a day of events always remains. Receipts stay for idempotency.
pub fn prune_event_store(db: &Db, pause: &mut dyn FnMut()) -> rusqlite::Result<Pruned> {
    let now = now_ms();
    let now_text = format_iso(now);
    // Fixed bounds: commits during the pass wait for the next one.
    let (projected, mark, pruned_through, legacy_through, head, last_receipt) =
        db.read(|connection| {
            let head: i64 = connection.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
                [],
                |row| row.get(0),
            )?;
            let receipt: i64 = connection.query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM orchestration_command_receipts",
                [],
                |row| row.get(0),
            )?;
            let sequence =
                |name| Ok::<_, rusqlite::Error>(read_mark(connection, name)?.map(|mark| mark.0));
            Ok((
                sequence("thread-projections")?.unwrap_or(0),
                read_mark(connection, PRUNE_MARK)?,
                sequence(PRUNED_THROUGH)?.unwrap_or(0),
                sequence(LEGACY_RECEIPTS_THROUGH)?,
                head,
                receipt,
            ))
        })?;

    let mut pruned = Pruned::default();
    let due = mark
        .as_ref()
        .filter(|(_, at)| parse_iso(at).is_some_and(|at| now - at >= RETAINED_HISTORY_MS));
    if let Some((marked, _)) = due {
        let through = (*marked).min(projected).max(pruned_through);
        if through > pruned_through {
            // Published first, so a resuming client takes a snapshot, never a partial replay.
            db.write(|connection| write_mark(connection, PRUNED_THROUGH, through, &now_text))?;
        }
        pruned.events += prune_events(db, through, head, pause)?;
    }
    if mark.is_none() || due.is_some() {
        db.write(|connection| write_mark(connection, PRUNE_MARK, head, &now_text))?;
    }

    // Catches threads deleted before purging existed, and any purge a crash interrupted. It runs
    // before the legacy prune, which then takes the v1 events of the threads it marks.
    pruned.purged = purge_threads(db, None, pause)?;

    let receipts_through = last_receipt.min(legacy_through.unwrap_or(last_receipt));
    pruned.events += prune_legacy_events(db, head, pause)?;
    let (receipts, left) = prune_legacy_receipts(db, receipts_through, pause)?;
    pruned.receipts = receipts;
    if Some(left) != legacy_through {
        db.write(|connection| write_mark(connection, LEGACY_RECEIPTS_THROUGH, left, &now_text))?;
    }
    Ok(pruned)
}

/// Rows whose prompt a later row borrows through `promptSequence` are its anchors and stay.
fn prompt_references(
    db: &Db,
    after: i64,
    through: i64,
    pause: &mut dyn FnMut(),
) -> rusqlite::Result<HashSet<i64>> {
    let mut referenced = HashSet::new();
    let mut cursor = after;
    while cursor < through {
        let end = (cursor + REFERENCE_SCAN_WINDOW).min(through);
        referenced.extend(db.read(|connection| {
            integers(
                connection,
                "SELECT json_extract(payload_json, '$.promptSequence') FROM orchestration_events
                 WHERE sequence > ?1 AND sequence <= ?2
                   AND event_type IN ('subagent.updated', 'turn-item.updated')
                   AND json_type(payload_json, '$.promptSequence') = 'integer'",
                [cursor, end],
            )
        })?);
        cursor = end;
        pause();
    }
    Ok(referenced)
}

fn prune_events(
    db: &Db,
    through: i64,
    head: i64,
    pause: &mut dyn FnMut(),
) -> rusqlite::Result<usize> {
    let mut referenced = prompt_references(db, through, head, pause)?;
    // Stream heads at or below the boundary are kept, so the anchors they borrow stay too.
    referenced.extend(db.read(|connection| {
        integers(
            connection,
            "SELECT json_extract(event.payload_json, '$.promptSequence')
             FROM (SELECT MAX(sequence) AS sequence FROM orchestration_events
                   GROUP BY aggregate_kind, stream_id) AS heads
             JOIN orchestration_events AS event ON event.sequence = heads.sequence
             WHERE heads.sequence <= ?1
               AND event.event_type IN ('subagent.updated', 'turn-item.updated')
               AND json_type(event.payload_json, '$.promptSequence') = 'integer'",
            [through],
        )
    })?);
    pause();
    let mut references_through = head;
    let mut deleted = 0;
    let mut cursor = 0;
    while cursor < through {
        let rows: Vec<(i64, bool)> = db.read(|connection| {
            connection
                .prepare_cached(
                    "SELECT event.sequence, CASE
                       WHEN event.application_event_version = 1 THEN 0
                       -- The legacy importer takes a thread without this for not yet imported.
                       WHEN event.event_type = 'thread.created' THEN 0
                       -- Codex usage history reads the selection a run attempt started with.
                       WHEN event.event_type = 'run.updated'
                         AND json_extract(event.payload_json, '$.status') = 'running' THEN 0
                       -- The newest row keeps each stream's high water and version.
                       WHEN event.sequence = (
                         SELECT MAX(newer.sequence) FROM orchestration_events AS newer
                         WHERE newer.aggregate_kind = event.aggregate_kind
                           AND newer.stream_id = event.stream_id) THEN 0
                       ELSE 1 END
                     FROM orchestration_events AS event
                     WHERE event.sequence > ?1 AND event.sequence <= ?2
                     ORDER BY event.sequence LIMIT ?3",
                )?
                .query_map(params![cursor, through, PAGE_SIZE as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect()
        })?;
        let candidates: Vec<i64> = rows.iter().filter(|row| row.1).map(|row| row.0).collect();
        if !candidates.is_empty() {
            deleted += db.write(|connection| {
                // Rows appended since the reference scan may borrow a prompt from a candidate.
                let appended: Vec<(i64, Option<i64>)> = connection
                    .prepare_cached(
                        "SELECT sequence, CASE
                           WHEN event_type IN ('subagent.updated', 'turn-item.updated')
                             AND json_type(payload_json, '$.promptSequence') = 'integer'
                           THEN json_extract(payload_json, '$.promptSequence') END
                         FROM orchestration_events WHERE sequence > ?1",
                    )?
                    .query_map([references_through], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?;
                for (sequence, prompt) in appended {
                    referenced.extend(prompt);
                    references_through = references_through.max(sequence);
                }
                let obsolete: Vec<i64> = candidates
                    .iter()
                    .copied()
                    .filter(|sequence| !referenced.contains(sequence))
                    .collect();
                delete_events(connection, &obsolete)
            })?;
        }
        // After every page, including the last, so the next loop starts a fresh slice.
        pause();
        match rows.last() {
            Some((last, _)) if rows.len() == PAGE_SIZE => cursor = *last,
            _ => break,
        }
    }
    Ok(deleted)
}

fn delete_events(connection: &Connection, sequences: &[i64]) -> rusqlite::Result<usize> {
    if sequences.is_empty() {
        return Ok(0);
    }
    connection
        .prepare_cached(
            "DELETE FROM orchestration_events
             WHERE sequence IN (SELECT value FROM json_each(?1))",
        )?
        .execute([json!(sequences).to_string()])
}

/// Imported legacy threads are served from v2 rows; their v1 events have no reader.
fn prune_legacy_events(db: &Db, through: i64, pause: &mut dyn FnMut()) -> rusqlite::Result<usize> {
    let mut deleted = 0;
    let mut cursor = 0;
    loop {
        let rows: Vec<(i64, bool)> = db.read(|connection| {
            connection
                .prepare_cached(
                    "SELECT event.sequence, event.aggregate_kind = 'thread' AND EXISTS (
                       SELECT 1 FROM orchestration_v2_legacy_imports AS legacy_import
                       WHERE legacy_import.thread_id = event.stream_id
                         AND legacy_import.transcript_imported_at IS NOT NULL)
                     FROM orchestration_events AS event
                       INDEXED BY idx_orchestration_events_application_sequence
                     WHERE event.application_event_version = 1
                       AND event.sequence > ?1 AND event.sequence <= ?2
                     ORDER BY event.sequence LIMIT ?3",
                )?
                .query_map(params![cursor, through, PAGE_SIZE as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect()
        })?;
        let obsolete: Vec<i64> = rows.iter().filter(|row| row.1).map(|row| row.0).collect();
        if !obsolete.is_empty() {
            deleted += db.write(|connection| delete_events(connection, &obsolete))?;
        }
        pause();
        match rows.last() {
            Some((last, _)) if rows.len() == PAGE_SIZE => cursor = *last,
            _ => return Ok(deleted),
        }
    }
}

/// The receipts of imported legacy threads; answers how many went and the newest that stays.
fn prune_legacy_receipts(
    db: &Db,
    through: i64,
    pause: &mut dyn FnMut(),
) -> rusqlite::Result<(usize, i64)> {
    let mut deleted = 0;
    let mut left = 0;
    let mut cursor = 0;
    loop {
        let rows: Vec<(i64, bool, bool)> = db.read(|connection| {
            connection
                .prepare_cached(
                    "SELECT rowid, legacy, legacy AND EXISTS (
                       SELECT 1 FROM orchestration_v2_legacy_imports AS legacy_import
                       WHERE legacy_import.thread_id = receipt.aggregate_id
                         AND legacy_import.transcript_imported_at IS NOT NULL)
                     FROM (SELECT rowid, aggregate_id,
                             command_type = 'legacy' AND aggregate_kind = 'thread' AS legacy
                           FROM orchestration_command_receipts
                           WHERE rowid > ?1 AND rowid <= ?2
                           ORDER BY rowid LIMIT ?3) AS receipt
                     ORDER BY rowid",
                )?
                .query_map(params![cursor, through, PAGE_SIZE as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect()
        })?;
        let obsolete: Vec<i64> = rows.iter().filter(|row| row.2).map(|row| row.0).collect();
        if let Some(kept) = rows.iter().rev().find(|row| row.1 && !row.2) {
            left = kept.0;
        }
        if !obsolete.is_empty() {
            deleted += db.write(|connection| {
                connection
                    .prepare_cached(
                        "DELETE FROM orchestration_command_receipts
                         WHERE rowid IN (SELECT value FROM json_each(?1))
                           AND command_type = 'legacy'",
                    )?
                    .execute([json!(obsolete).to_string()])
            })?;
        }
        pause();
        match rows.last() {
            Some(last) if rows.len() == PAGE_SIZE => cursor = last.0,
            _ => return Ok((deleted, left)),
        }
    }
}

/// The deleted threads to purge: the one just deleted with the deleted sources it was the last to
/// show, or every one that still holds something.
///
/// A run fork shows its source's history without copying it, through any chain of forks, and a
/// pending merge-back still reads its source. Such a thread keeps its content until every live
/// thread that shows it is deleted too.
fn purgeable(connection: &Connection, deleted: Option<&str>) -> rusqlite::Result<Vec<String>> {
    let candidates = if deleted.is_some() {
        "SELECT ?1
         UNION
         SELECT json_extract(fork.payload_json, '$.forkedFrom.threadId')
         FROM candidate
         JOIN orchestration_v2_projection_threads AS fork ON fork.thread_id = candidate.thread_id
         WHERE json_extract(fork.payload_json, '$.forkedFrom.type') = 'run'"
    } else {
        "SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NOT NULL"
    };
    // The delete's own purge always runs; the sweep only takes threads with something left.
    let holds_content = if deleted.is_some() {
        "1".to_owned()
    } else {
        let tables = DELETED_THREAD_CONTENT_TABLES.map(|table| {
            format!("EXISTS (SELECT 1 FROM {table} WHERE thread_id = thread.thread_id)")
        });
        format!(
            "thread.title <> '{DELETED_THREAD_TITLE}'
             -- A thread renamed to the placeholder still has its first title in thread.created.
             OR EXISTS (
               SELECT 1 FROM orchestration_events
                 INDEXED BY idx_orchestration_events_agent_stream_sequence
               WHERE application_event_version = 2 AND aggregate_kind = 'thread'
                 AND stream_id = thread.thread_id
                 AND event_type IN ('thread.created', 'thread.deleted')
                 AND json_extract(payload_json, '$.title') IS NOT '{DELETED_THREAD_TITLE}')
             OR json_type(thread.payload_json, '$.guestShare') IS NOT NULL
             -- An interrupted pass leaves events the purge does not keep.
             OR EXISTS (
               SELECT 1 FROM orchestration_events
                 INDEXED BY idx_orchestration_events_agent_stream_sequence
               WHERE application_event_version = 2 AND aggregate_kind = 'thread'
                 AND stream_id = thread.thread_id AND NOT {KEPT_EVENT})
             -- The purge deletes settled requests and clears a failed one's error.
             OR EXISTS (
               SELECT 1 FROM orchestration_v2_effect_outbox AS effect
               WHERE effect.thread_id = thread.thread_id
                 AND effect.effect_type <> 'thread-content.purge'
                 AND (effect.status IN ('succeeded', 'cancelled')
                      OR (effect.status = 'failed' AND effect.last_error IS NOT NULL)))
             OR {}",
            tables.join(" OR ")
        )
    };
    connection
        .prepare(&format!(
            "WITH RECURSIVE shown(thread_id) AS (
               SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL
               UNION
               SELECT transfer.source_thread_id
               FROM orchestration_v2_projection_context_transfers AS transfer
               JOIN orchestration_v2_projection_threads AS target
                 ON target.thread_id = transfer.target_thread_id
               WHERE transfer.type = 'merge_back' AND transfer.status = 'pending'
                 AND target.deleted_at IS NULL
               UNION
               SELECT json_extract(fork.payload_json, '$.forkedFrom.threadId')
               FROM shown
               JOIN orchestration_v2_projection_threads AS fork ON fork.thread_id = shown.thread_id
               WHERE json_extract(fork.payload_json, '$.forkedFrom.type') = 'run'
             ),
             candidate(thread_id) AS ({candidates})
             SELECT thread.thread_id
             FROM candidate
             JOIN orchestration_v2_projection_threads AS thread
               ON thread.thread_id = candidate.thread_id
             WHERE thread.deleted_at IS NOT NULL
               AND thread.thread_id NOT IN (SELECT thread_id FROM shown WHERE thread_id IS NOT NULL)
               -- Earlier effects still read the thread; a later purge or sweep takes it.
               AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_effect_outbox AS effect
                 WHERE effect.thread_id = thread.thread_id
                   AND effect.status IN ('pending', 'running')
                   AND effect.effect_type NOT IN ('thread-content.purge', 'thread-title.generate'))
               -- A live parent settles its delegated task from this child's runs.
               AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_subagents AS task
                 JOIN orchestration_v2_projection_threads AS parent
                   ON parent.thread_id = task.thread_id
                 WHERE task.child_thread_id = thread.thread_id
                   AND task.status IN ('idle', 'pending', 'running', 'waiting')
                   AND parent.deleted_at IS NULL)
               AND ({holds_content})"
        ))?
        .query_map(rusqlite::params_from_iter(deleted), |row| row.get(0))?
        .collect()
}

/// Events a purge leaves, as the pruner leaves them for any stream.
const KEPT_EVENT: &str = "(event_type IN ('thread.created', 'thread.deleted')
     OR (event_type = 'run.updated' AND json_extract(payload_json, '$.status') = 'running'))";

/// A re-import restores a deleted thread in one transaction, and each purge statement commits on
/// its own, so each checks again that the thread is still deleted.
const STILL_DELETED: &str = "EXISTS (SELECT 1 FROM orchestration_v2_projection_threads
     WHERE thread_id = ?1 AND deleted_at IS NOT NULL)";

const TOMBSTONE: &str = "(SELECT json_remove(json_set(payload_json, '$.title', ?2), '$.guestShare')
     FROM orchestration_v2_projection_threads WHERE thread_id = ?1)";

fn purge_threads(
    db: &Db,
    deleted: Option<&str>,
    pause: &mut dyn FnMut(),
) -> rusqlite::Result<usize> {
    let threads = db.read(|connection| purgeable(connection, deleted))?;
    let mut purged = 0;
    for thread in threads {
        purged += purge_thread(db, &thread, pause)?;
    }
    Ok(purged)
}

fn purge_thread(db: &Db, thread_id: &str, pause: &mut dyn FnMut()) -> rusqlite::Result<usize> {
    let mut purged = 0;
    let titled = |sql: &str| {
        db.write(|connection| connection.execute(sql, params![thread_id, DELETED_THREAD_TITLE]))
    };
    titled(&format!(
        "UPDATE orchestration_events
         SET payload_json = json_remove(json_set(payload_json, '$.title', ?2), '$.guestShare')
         WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1
           AND event_type IN ('thread.created', 'thread.deleted') AND {STILL_DELETED}"
    ))?;
    // The head row only holds the stream's position, so any other head becomes the tombstone.
    // First, so the head never borrows a prompt from an anchor already deleted below.
    titled(&format!(
        "UPDATE orchestration_events
         SET event_type = 'thread.deleted', payload_json = {TOMBSTONE}, metadata_json = '{{}}'
         WHERE sequence = (SELECT MAX(sequence) FROM orchestration_events
                           WHERE application_event_version = 2 AND aggregate_kind = 'thread'
                             AND stream_id = ?1)
           AND NOT {KEPT_EVENT} AND {STILL_DELETED}"
    ))?;
    let mut drain = |sql: &str| -> rusqlite::Result<()> {
        loop {
            let deleted = db.write(|connection| {
                connection.execute(sql, params![thread_id, PURGE_BATCH_SIZE as i64])
            })?;
            purged += deleted;
            pause();
            if deleted < PURGE_BATCH_SIZE {
                return Ok(());
            }
        }
    };
    for table in DELETED_THREAD_CONTENT_TABLES {
        drain(&format!(
            "DELETE FROM {table}
             WHERE rowid IN (SELECT rowid FROM {table} WHERE thread_id = ?1 LIMIT ?2)
               AND {STILL_DELETED}"
        ))?;
    }
    // Newest first: a row borrowing its prompt goes before the anchor it borrows from.
    drain(&format!(
        "DELETE FROM orchestration_events
         WHERE sequence IN (
           SELECT sequence FROM orchestration_events
             INDEXED BY idx_orchestration_events_agent_stream_sequence
           WHERE application_event_version = 2 AND aggregate_kind = 'thread' AND stream_id = ?1
             AND NOT {KEPT_EVENT}
             AND sequence < (SELECT MAX(sequence) FROM orchestration_events
                             WHERE application_event_version = 2 AND aggregate_kind = 'thread'
                               AND stream_id = ?1)
           ORDER BY sequence DESC LIMIT ?2)
           AND {STILL_DELETED}"
    ))?;
    db.write(|connection| {
        connection.execute(
            &format!(
                "DELETE FROM orchestration_v2_effect_outbox
                 WHERE thread_id = ?1 AND status IN ('succeeded', 'cancelled') AND {STILL_DELETED}"
            ),
            [thread_id],
        )
    })?;
    // A failed request stays as the marker that keeps a deleted thread's worktree, so only its
    // text goes.
    titled(&format!(
        "UPDATE orchestration_v2_effect_outbox
         SET payload_json = CASE
               WHEN json_type(payload_json, '$.title') = 'text'
                 THEN json_set(payload_json, '$.title', ?2)
               ELSE json_remove(payload_json, '$.feedback', '$.answers') END,
             last_error = NULL
         WHERE thread_id = ?1 AND status = 'failed' AND {STILL_DELETED}"
    ))?;
    // Its v1 events then go with the legacy prune, and no import refills it.
    db.write(|connection| {
        connection.execute(
            &format!(
                "UPDATE orchestration_v2_legacy_imports SET transcript_imported_at = ?2
                 WHERE thread_id = ?1 AND transcript_imported_at IS NULL AND {STILL_DELETED}"
            ),
            params![thread_id, now_iso()],
        )
    })?;
    // Last, because the new title is what marks the purge as done.
    titled(&format!(
        "UPDATE projection_threads SET title = ?2 WHERE thread_id = ?1 AND {STILL_DELETED}"
    ))?;
    titled(&format!(
        "UPDATE orchestration_v2_projection_threads SET title = ?2, payload_json = {TOMBSTONE}
         WHERE thread_id = ?1 AND deleted_at IS NOT NULL"
    ))?;
    Ok(purged)
}

/// `purgeDeletedThread`: removes a deleted thread's conversation, and that of deleted fork
/// sources it alone kept.
pub fn purge_deleted_thread(db: &Db, thread_id: &str) -> rusqlite::Result<usize> {
    purge_threads(db, Some(thread_id), &mut || {})
}
