//! Replays the frames captured from the TS dev server (`t3-protocol/tests/fixtures`) through the
//! client store and checks the state a UI would show.

use std::collections::HashMap;

use serde_json::Value;
use t3_client::store::{RowsChange, ShellState, ThreadDetail, ThreadIndicator};
use t3_client::t3_protocol::common::RunStatus;
use t3_client::t3_protocol::methods;
use t3_client::t3_protocol::shell::ShellStreamItem;
use t3_client::t3_protocol::thread::{
    ProjectedTurnItem, RuntimeRequestStatus, ThreadStreamItem, TurnItemBody,
};

/// Stream items of every subscription to `method`, in arrival order.
fn stream_items(fixture: &str, method: &str) -> Vec<Value> {
    let path = format!(
        "{}/../t3-protocol/tests/fixtures/{fixture}.ndjson",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut methods_by_id = HashMap::new();
    let mut items = Vec::new();
    for line in text.lines() {
        let record: Value = serde_json::from_str(line).unwrap();
        let frame: Value = serde_json::from_str(record["frame"].as_str().unwrap()).unwrap();
        match (record["dir"].as_str(), frame["_tag"].as_str()) {
            (Some("sent"), Some("Request")) => {
                methods_by_id.insert(frame["id"].clone(), frame["tag"].clone());
            }
            (Some("received"), Some("Chunk"))
                if methods_by_id
                    .get(&frame["requestId"])
                    .and_then(Value::as_str)
                    == Some(method) =>
            {
                items.extend(frame["values"].as_array().unwrap().iter().cloned());
            }
            _ => {}
        }
    }
    items
}

fn thread_items(fixture: &str) -> Vec<ThreadStreamItem> {
    stream_items(fixture, methods::SUBSCRIBE_THREAD)
        .into_iter()
        .map(|value| serde_json::from_value(value).unwrap())
        .collect()
}

/// Applies a whole thread stream, checking that every reported splice matches the row count.
fn replay_thread(fixture: &str) -> ThreadDetail {
    let mut items = thread_items(fixture).into_iter();
    let Some(ThreadStreamItem::Snapshot(snapshot)) = items.next() else {
        panic!("{fixture}: the thread stream starts with a snapshot")
    };
    let mut detail = ThreadDetail::from_snapshot(*snapshot);
    for item in items {
        let before = detail.rows.len();
        let change = detail.apply(item).expect("in sync");
        if let RowsChange::Splice { old, new_len } = change.rows {
            assert!(
                old.end <= before,
                "{fixture}: splice {old:?} past {before} rows"
            );
            assert_eq!(before - old.len() + new_len, detail.rows.len(), "{fixture}");
        }
        assert_positions(&detail.rows);
    }
    detail
}

fn assert_positions(rows: &[ProjectedTurnItem]) {
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.position, index as u64);
    }
    for pair in rows.windows(2) {
        assert!(pair[0].item.base.ordinal < pair[1].item.base.ordinal);
    }
}

fn row_ids(rows: &[ProjectedTurnItem]) -> Vec<&str> {
    rows.iter().map(|row| row.source_item_id.as_str()).collect()
}

#[test]
fn shell_snapshot_synchronizes() {
    let mut shell = ShellState::default();
    let mut snapshots = 0;
    for value in stream_items("session-list", methods::SUBSCRIBE_SHELL) {
        let item: ShellStreamItem = serde_json::from_value(value).unwrap();
        snapshots += usize::from(matches!(item, ShellStreamItem::Snapshot { .. }));
        shell.apply(item);
    }
    assert!(snapshots >= 1);
    assert!(shell.synchronized);
    assert!(shell.cursor > 0);
}

#[test]
fn shell_deltas_track_a_running_thread() {
    let mut shell = ShellState::default();
    let mut indicators: HashMap<String, Vec<ThreadIndicator>> = HashMap::new();
    for value in stream_items("turn-question", methods::SUBSCRIBE_SHELL) {
        let item: ShellStreamItem = serde_json::from_value(value).unwrap();
        let stale = item.sequence().is_some_and(|s| s <= shell.cursor)
            && !matches!(item, ShellStreamItem::Snapshot { .. });
        let changed = shell.apply(item);
        assert!(
            !(stale && changed),
            "a delta at or below the cursor is dropped"
        );
        for thread in shell.threads.values() {
            let indicator = ThreadIndicator::of(thread);
            let seen = indicators.entry(thread.id.clone()).or_default();
            if seen.last() != Some(&indicator) {
                seen.push(indicator);
            }
        }
    }
    let project = &shell.projects[0];
    let threads = shell.project_threads(&project.id);
    assert_eq!(
        threads.len(),
        2,
        "the approval thread and the question thread"
    );
    assert!(threads[0].updated_at >= threads[1].updated_at);
    let question_thread = threads
        .iter()
        .find(|thread| indicators[&thread.id].contains(&ThreadIndicator::Input))
        .expect("a thread waited on a question");
    assert_eq!(
        indicators[&question_thread.id],
        [
            ThreadIndicator::Working,
            ThreadIndicator::Input,
            ThreadIndicator::Working
        ],
        "the pending question shows while it waits"
    );
    // Applying the same delta again is a no-op.
    let replay: Vec<ShellStreamItem> = stream_items("turn-question", methods::SUBSCRIBE_SHELL)
        .into_iter()
        .map(|value| serde_json::from_value(value).unwrap())
        .filter(|item: &ShellStreamItem| matches!(item, ShellStreamItem::ThreadUpdated { .. }))
        .collect();
    assert!(!shell.apply(replay.last().unwrap().clone()));
}

#[test]
fn live_events_build_the_same_timeline_as_the_next_snapshot() {
    let live = replay_thread("turn-approval");
    let ThreadStreamItem::Snapshot(later) = thread_items("turn-dispatch-decline")
        .into_iter()
        .next()
        .unwrap()
    else {
        panic!("snapshot expected")
    };
    let server_rows = &later.projection.visible_turn_items;
    let live_ids = row_ids(&live.rows);
    assert!(live_ids.len() >= 8, "rows: {live_ids:?}");
    assert_eq!(
        live_ids,
        row_ids(server_rows)[..live_ids.len()],
        "rows derived from live events match the server's projection"
    );
    // Streamed text ends where the server's stored text does.
    for row in &live.rows {
        let server = server_rows
            .iter()
            .find(|s| s.source_item_id == row.source_item_id)
            .unwrap();
        if let (
            TurnItemBody::AssistantMessage { text, .. },
            TurnItemBody::AssistantMessage {
                text: server_text, ..
            },
        ) = (&row.item.body, &server.item.body)
        {
            assert_eq!(text, server_text);
        }
    }
    let approval = live
        .rows
        .iter()
        .find_map(|row| match &row.item.body {
            TurnItemBody::ApprovalRequest { request_id, .. } => Some(request_id.clone()),
            _ => None,
        })
        .expect("an approval row");
    assert_eq!(
        live.runtime_request(&approval).map(|r| r.status),
        Some(RuntimeRequestStatus::Resolved)
    );
    assert!(!live.is_pending(&approval));
    assert!(live.pending_cards().next().is_none());
}

#[test]
fn approval_is_pending_until_answered() {
    let mut items = thread_items("turn-approval").into_iter();
    let Some(ThreadStreamItem::Snapshot(snapshot)) = items.next() else {
        panic!("snapshot expected")
    };
    let mut detail = ThreadDetail::from_snapshot(*snapshot);
    let mut saw_pending_card = false;
    let mut saw_active_run = false;
    for item in items {
        detail.apply(item).unwrap();
        saw_active_run |= detail.active_run().is_some();
        if let Some((request, item)) = detail.pending_cards().next() {
            assert!(!request.is_question());
            assert!(matches!(item.body, TurnItemBody::ApprovalRequest { .. }));
            saw_pending_card = true;
        }
    }
    assert!(saw_pending_card);
    assert!(saw_active_run);
    assert!(detail.active_run().is_none(), "the run finished");
}

#[test]
fn question_card_carries_its_questions() {
    let mut items = thread_items("turn-question").into_iter();
    let Some(ThreadStreamItem::Snapshot(snapshot)) = items.next() else {
        panic!("snapshot expected")
    };
    let mut detail = ThreadDetail::from_snapshot(*snapshot);
    let mut asked = None;
    for item in items {
        detail.apply(item).unwrap();
        if asked.is_none()
            && let Some((request, item)) = detail.pending_question()
        {
            let TurnItemBody::UserInputRequest { questions, .. } = &item.body else {
                panic!("question item expected")
            };
            asked = Some((request.id.clone(), questions[0].id.clone()));
        }
    }
    let (request_id, question_id) = asked.expect("a pending question");
    assert_eq!(question_id, "schema_vs_ui_flexibility");
    assert!(!detail.is_pending(&request_id), "answered by the end");
}

#[test]
fn interrupt_ends_the_active_run() {
    let detail = replay_thread("turn-interrupt");
    let types: Vec<&str> = detail
        .rows
        .iter()
        .map(|row| row.item.body.type_name())
        .collect();
    assert!(types.contains(&"run_interrupt_request"), "{types:?}");
    assert!(detail.active_run().is_none());
    assert!(
        detail
            .runs
            .iter()
            .any(|run| run.status == RunStatus::Interrupted),
        "{:?}",
        detail.runs.iter().map(|r| r.status).collect::<Vec<_>>()
    );
}

#[test]
fn stale_events_are_dropped() {
    let items = thread_items("turn-approval");
    let ThreadStreamItem::Snapshot(snapshot) = items[0].clone() else {
        panic!("snapshot expected")
    };
    let mut detail = ThreadDetail::from_snapshot(*snapshot);
    let event = items
        .iter()
        .find(|item| matches!(item, ThreadStreamItem::Event { .. }))
        .unwrap()
        .clone();
    detail.apply(event.clone()).unwrap();
    assert!(detail.apply(event).unwrap().is_empty());
}

#[test]
fn rows_change_merges_into_one_splice() {
    let mut change = RowsChange::Splice {
        old: 3..3,
        new_len: 1,
    };
    change.merge(RowsChange::Splice {
        old: 3..4,
        new_len: 1,
    });
    assert_eq!(
        change,
        RowsChange::Splice {
            old: 3..3,
            new_len: 1
        }
    );
    change.merge(RowsChange::Splice {
        old: 0..1,
        new_len: 1,
    });
    assert_eq!(
        change,
        RowsChange::Splice {
            old: 0..3,
            new_len: 4
        }
    );
}
