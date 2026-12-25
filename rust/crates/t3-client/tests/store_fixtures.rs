//! Replays the frames captured from the TS dev server (`t3-protocol/tests/fixtures`) through the
//! client store and checks the state a UI would show.

use std::collections::HashMap;

use serde_json::{Value, json};
use t3_client::status::ThreadIndicator;
use t3_client::store::{
    DraftAnswer, NeedsResync, RowsChange, ShellState, ThreadDetail, build_answers,
    is_option_selected, resolve_answer, set_custom_answer, toggle_option,
};
use t3_client::t3_protocol::common::RunStatus;
use t3_client::t3_protocol::methods;
use t3_client::t3_protocol::shell::ShellStreamItem;
use t3_client::t3_protocol::thread::{
    ItemStatus, ProjectedTurnItem, Run, RuntimeRequestStatus, TextDelta, TextDeltaTarget,
    ThreadStreamItem, TurnItemBody, UserInputQuestion,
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
        shell.apply(0, item).expect("in sync");
    }
    assert!(snapshots >= 1);
    assert!(shell.is_synchronized(0));
    assert!(shell.cursor(0) > 0);
}

/// A second server's snapshot, loss and removal leave the first one's rows alone.
#[test]
fn servers_share_one_shell_without_touching_each_other() {
    let snapshot = |id: &str| -> ShellStreamItem {
        serde_json::from_value(json!({"kind":"snapshot","snapshot":{"schemaVersion":2,
            "snapshotSequence":5,"threads":[],"archivedThreads":[],"projects":[{"id":id,
            "title":id,"workspaceRoot":"/tmp/demo","defaultModelSelection":null,"scripts":[],
            "createdAt":"2026-12-12T10:00:00.000Z","updatedAt":"2026-12-12T10:00:00.000Z"}]}}))
        .unwrap()
    };
    let ids = |shell: &ShellState| -> Vec<(String, u32)> {
        let projects = shell.projects.iter();
        projects.map(|p| (p.id.clone(), p.server)).collect()
    };
    let mut shell = ShellState::default();
    shell.apply(1, snapshot("a")).unwrap();
    shell.apply(2, snapshot("b")).unwrap();
    shell.resubscribed(1);
    assert_eq!(shell.cursor(2), 5);
    shell.apply(1, snapshot("a2")).unwrap();
    assert_eq!(ids(&shell), [("a2".into(), 1), ("b".into(), 2)]);
    assert_eq!(ids(&shell.of_server(2)), [("b".into(), 2)]);
    shell.remove_server(1);
    assert_eq!(ids(&shell), [("b".into(), 2)]);
}

#[test]
fn shell_deltas_track_a_running_thread() {
    let mut shell = ShellState::default();
    let mut indicators: HashMap<String, Vec<ThreadIndicator>> = HashMap::new();
    for value in stream_items("turn-question", methods::SUBSCRIBE_SHELL) {
        let item: ShellStreamItem = serde_json::from_value(value).unwrap();
        let stale = item.sequence().is_some_and(|s| s <= shell.cursor(0))
            && !matches!(item, ShellStreamItem::Snapshot { .. });
        let changed = shell.apply(0, item).expect("in sync");
        assert!(
            !(stale && changed),
            "a delta at or below the cursor is dropped"
        );
        for thread in shell.threads.values() {
            let indicator = shell.family.indicator(thread);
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
    assert!(!shell.apply(0, replay.last().unwrap().clone()).unwrap());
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
        saw_active_run |= detail.activity_run().is_some();
        if let Some((request, item)) = detail.pending_cards().next() {
            assert!(!request.is_question());
            assert!(matches!(item.body, TurnItemBody::ApprovalRequest { .. }));
            saw_pending_card = true;
        }
    }
    assert!(saw_pending_card);
    assert!(saw_active_run);
    assert!(detail.activity_run().is_none(), "the run finished");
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
    assert!(detail.activity_run().is_none());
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

fn first_snapshot(fixture: &str) -> ThreadDetail {
    let Some(ThreadStreamItem::Snapshot(snapshot)) = thread_items(fixture).into_iter().next()
    else {
        panic!("{fixture}: snapshot expected")
    };
    ThreadDetail::from_snapshot(*snapshot)
}

/// A `run.created` / `run.updated` event for a copy of the detail's first run.
fn run_event(detail: &ThreadDetail, kind: &str, ordinal: u64, status: &str) -> ThreadStreamItem {
    let mut run = serde_json::to_value(&detail.runs[0]).unwrap();
    run["id"] = format!("run:test:{ordinal}").into();
    run["ordinal"] = ordinal.into();
    run["status"] = status.into();
    serde_json::from_value(json!({
        "kind": "event",
        "sequence": detail.cursor + 1,
        "event": {
            "id": format!("event:{kind}:{ordinal}:{status}"),
            "threadId": detail.thread.id,
            "occurredAt": "2026-12-12T13:00:00.000Z",
            "type": kind,
            "payload": run,
        },
    }))
    .unwrap()
}

#[test]
fn a_queued_follow_up_is_neither_live_nor_what_stop_interrupts() {
    let mut detail = first_snapshot("turn-dispatch-decline");
    detail
        .apply(run_event(&detail, "run.created", 7, "running"))
        .unwrap();
    detail
        .apply(run_event(&detail, "run.created", 8, "queued"))
        .unwrap();
    let id = |run: Option<&Run>| run.map(|run| run.id.clone());
    assert_eq!(id(detail.activity_run()), Some("run:test:7".into()));
    assert_eq!(id(detail.interruptible_run()), Some("run:test:7".into()));

    // Waiting on the user: still the live run, and still what Stop ends.
    detail
        .apply(run_event(&detail, "run.updated", 7, "waiting"))
        .unwrap();
    assert_eq!(id(detail.activity_run()), Some("run:test:7".into()));
    assert_eq!(detail.interruptible_run(), None);

    // Only the queued follow-up is left: nothing is live, so Stop and the timer go away.
    detail
        .apply(run_event(&detail, "run.updated", 7, "completed"))
        .unwrap();
    assert_eq!(detail.activity_run(), None);
    assert_eq!(detail.interruptible_run(), None);
}

#[test]
fn a_waiting_message_is_held_until_its_turn_ends() {
    let mut detail = first_snapshot("turn-dispatch-decline");
    let event = |detail: &ThreadDetail, text: &str| {
        serde_json::from_value(json!({
            "kind": "event",
            "sequence": detail.cursor + 1,
            "event": {
                "id": format!("event:{text}"),
                "threadId": detail.thread.id,
                "occurredAt": "2026-12-12T13:00:00.000Z",
                "type": "message.updated",
                "payload": {
                    "createdBy": "user", "creationSource": "web", "id": "waiting",
                    "threadId": detail.thread.id, "runId": "run:test:8", "nodeId": null,
                    "role": "user", "text": text, "attachments": [], "streaming": false,
                    "createdAt": "2026-12-12T13:00:00.000Z",
                    "updatedAt": "2026-12-12T13:00:00.000Z",
                },
            },
        }))
        .unwrap()
    };
    let held = |detail: &ThreadDetail| {
        let mut messages = detail.messages.iter();
        let found = messages.find(|message| message.id == "waiting");
        found.map(|message| message.text.clone())
    };
    detail.apply(event(&detail, "first")).unwrap();
    detail
        .apply(run_event(&detail, "run.created", 8, "queued"))
        .unwrap();
    detail.apply(event(&detail, "edited")).unwrap();
    assert_eq!(held(&detail).as_deref(), Some("edited"));
    detail
        .apply(run_event(&detail, "run.updated", 8, "completed"))
        .unwrap();
    assert_eq!(held(&detail), None);
}

fn question(id: &str, extra: Value) -> UserInputQuestion {
    let mut value = json!({
        "id": id,
        "header": "Header",
        "question": "Which one?",
        "options": [
            {"label": "Alpha", "description": "first"},
            {"label": "Beta", "description": "second", "value": "beta-value"},
        ],
    });
    value
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(value).unwrap()
}

#[test]
fn typed_text_wins_over_a_chosen_option() {
    let single = question("q", json!({}));
    let mut draft = DraftAnswer::default();
    assert_eq!(resolve_answer(&single, Some(&draft)), None);
    assert!(toggle_option(&single, &mut draft, "Alpha"));
    assert_eq!(resolve_answer(&single, Some(&draft)), Some(json!("Alpha")));
    assert!(is_option_selected(&single, Some(&draft), "Alpha"));
    // Typing over the choice answers with the text and unchecks the option.
    set_custom_answer(&single, &mut draft, "  my own words ");
    assert_eq!(
        resolve_answer(&single, Some(&draft)),
        Some(json!("my own words"))
    );
    assert!(!is_option_selected(&single, Some(&draft), "Alpha"));
    // Picking again clears the text.
    assert!(toggle_option(&single, &mut draft, "beta-value"));
    assert_eq!(draft.custom, "");
    assert_eq!(
        resolve_answer(&single, Some(&draft)),
        Some(json!("beta-value"))
    );
    // An option value is exact; a label only matches options without one.
    assert!(!toggle_option(&single, &mut draft, "Beta"));
}

#[test]
fn multi_select_answers_with_an_array() {
    let multi = question("m", json!({"multiSelect": true}));
    let mut draft = DraftAnswer::default();
    // Checking nothing answers "none of these".
    assert_eq!(resolve_answer(&multi, Some(&draft)), Some(json!([])));
    toggle_option(&multi, &mut draft, "Alpha");
    toggle_option(&multi, &mut draft, "beta-value");
    assert_eq!(
        resolve_answer(&multi, Some(&draft)),
        Some(json!(["Alpha", "beta-value"]))
    );
    toggle_option(&multi, &mut draft, "Alpha");
    assert_eq!(
        resolve_answer(&multi, Some(&draft)),
        Some(json!(["beta-value"]))
    );

    let required = question(
        "r",
        json!({"multiSelect": true, "required": true, "minSelections": 2}),
    );
    let mut draft = DraftAnswer::default();
    set_custom_answer(&required, &mut draft, "text can't stand in");
    assert_eq!(resolve_answer(&required, Some(&draft)), None);
    toggle_option(&required, &mut draft, "Alpha");
    assert_eq!(resolve_answer(&required, Some(&draft)), None, "one of two");
    toggle_option(&required, &mut draft, "beta-value");
    assert_eq!(
        resolve_answer(&required, Some(&draft)),
        Some(json!(["Alpha", "beta-value"]))
    );
}

#[test]
fn custom_text_is_per_question() {
    let questions = [question("first", json!({})), question("second", json!({}))];
    let mut drafts: HashMap<String, DraftAnswer> = HashMap::new();
    set_custom_answer(
        &questions[0],
        drafts.entry("first".into()).or_default(),
        "typed for the first",
    );
    assert_eq!(
        build_answers(&questions, &drafts),
        None,
        "second unanswered"
    );
    toggle_option(
        &questions[1],
        drafts.entry("second".into()).or_default(),
        "Alpha",
    );
    let answers = build_answers(&questions, &drafts).unwrap();
    assert_eq!(answers["first"], json!("typed for the first"));
    assert_eq!(answers["second"], json!("Alpha"));

    // An optional question left blank gets no entry.
    let optional = [question("opt", json!({"required": false}))];
    assert_eq!(
        build_answers(&optional, &HashMap::new()),
        Some(Default::default())
    );
}

#[test]
fn a_patch_for_an_unknown_thread_asks_for_a_snapshot() {
    let mut shell = ShellState::default();
    for value in stream_items("turn-question", methods::SUBSCRIBE_SHELL) {
        shell
            .apply(0, serde_json::from_value(value).unwrap())
            .expect("in sync");
    }
    let known = shell.threads.keys().next().cloned().expect("a thread");
    let patch = |sequence: u64, thread_id: &str| -> ShellStreamItem {
        serde_json::from_value(json!({
            "kind": "thread.patched",
            "sequence": sequence,
            "location": "active",
            "threadId": thread_id,
            "patch": {"title": "Renamed"},
        }))
        .unwrap()
    };
    let cursor = shell.cursor(0);
    assert_eq!(shell.apply(0, patch(cursor + 1, &known)), Ok(true));
    assert_eq!(shell.threads[&known].title, "Renamed");
    assert_eq!(
        shell.apply(0, patch(cursor + 2, "thread-nobody-has")),
        Err(NeedsResync)
    );
}

#[test]
fn text_deltas_append_in_place_and_resync_when_off() {
    let mut detail = first_snapshot("turn-dispatch-decline");
    // Turn the last reply back into a streaming one.
    let row = detail
        .rows
        .iter()
        .rposition(|row| matches!(row.item.body, TurnItemBody::AssistantMessage { .. }))
        .unwrap();
    let id = detail.rows[row].item.base.id.clone();
    for item in detail
        .items
        .iter_mut()
        .chain(detail.rows.iter_mut().map(|row| &mut row.item))
        .filter(|item| item.base.id == id)
    {
        item.base.status = ItemStatus::Running;
        if let TurnItemBody::AssistantMessage {
            text, streaming, ..
        } = &mut item.body
        {
            *text = "héllo".into();
            *streaming = true;
        }
    }
    let delta = |sequence: u64, offset: u64, chunk: &str, done: bool| {
        ThreadStreamItem::TextDelta(TextDelta {
            sequence,
            target: TextDeltaTarget::TurnItem,
            id: id.clone(),
            offset,
            chunk: chunk.into(),
            occurred_at: format!("2026-12-12T13:00:0{sequence}.000Z"),
            mirror_item_id: None,
            updated_at: None,
            mirror_updated_at: None,
            done: done.then_some(true),
        })
    };
    let base = detail.cursor;
    let version = detail.item_version(&id);
    let change = detail.apply(delta(base + 1, 5, " wörld", false)).unwrap();
    assert_eq!(
        change.rows,
        RowsChange::Splice {
            old: row..row + 1,
            new_len: 1
        }
    );
    assert!(detail.item_version(&id) > version, "the row redraws");
    // Offsets count UTF-16 units; the omitted updatedAt falls back to occurredAt.
    let change = detail.apply(delta(base + 2, 11, "!", true)).unwrap();
    assert!(!change.is_empty());
    let item = &detail.rows[row].item;
    assert_eq!(item.base.status, ItemStatus::Completed);
    assert_eq!(
        item.base.updated_at,
        format!("2026-12-12T13:00:0{}.000Z", base + 2)
    );
    assert_eq!(item.base.completed_at.as_ref(), Some(&item.base.updated_at));
    let TurnItemBody::AssistantMessage {
        text, streaming, ..
    } = &item.body
    else {
        panic!()
    };
    assert_eq!((text.as_str(), *streaming), ("héllo wörld!", false));
    assert_eq!(detail.items.iter().find(|i| i.base.id == id), Some(item));
    // A delta for a reply that stopped streaming means the client is out of sync.
    assert_eq!(
        detail.apply(delta(base + 3, 12, "?", false)),
        Err(NeedsResync)
    );
}
