//! The opt-in snapshot compactions a guest stream takes (`boundedSnapshotResponseFields`):
//! `dedupeBodies` (`dedupeSnapshotBodies`), `compactTurnItems` (`omitLocalVisibleTurnItems`) and
//! `compactIds` (the `withRecordIdTable` encoder).

use std::collections::HashMap;

use serde_json::{Map, Value, json};

fn id_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn is_local(projection: &Value, row: &Value) -> bool {
    row["visibility"] == "local" || row["sourceThreadId"] == projection["thread"]["id"]
}

fn records<'a>(projection: &'a Value, key: &str) -> HashMap<String, &'a Value> {
    projection[key]
        .as_array()
        .into_iter()
        .flatten()
        .map(|record| (id_text(&record["id"]), record))
        .collect()
}

/// `dedupeTurnItemBodies`: `record` finds what the client holds in `messages`, `checkpoints` or
/// `subagents` under an id.
pub fn dedupe_item<'a>(
    item: &mut Value,
    record: &impl Fn(&'static str, &str) -> Option<&'a Value>,
) {
    match item["type"].as_str() {
        Some("user_message" | "assistant_message") => {
            let text = item["text"].as_str().unwrap_or_default();
            if !text.is_empty()
                && record("messages", &id_text(&item["messageId"]))
                    .is_some_and(|message| message["text"].as_str() == Some(text))
            {
                item["text"] = json!("");
                item["textOmitted"] = json!(true);
            }
        }
        Some("checkpoint") => {
            let files = &item["files"];
            if files.as_array().is_some_and(|files| !files.is_empty())
                && record("checkpoints", &id_text(&item["checkpointId"]))
                    .is_some_and(|checkpoint| &checkpoint["files"] == files)
            {
                item["files"] = json!([]);
                item["filesOmitted"] = json!(true);
            }
        }
        Some("subagent") => {
            if let Some(previous) = record("subagents", &id_text(&item["subagentId"])) {
                dedupe_subagent(item, previous);
            }
        }
        _ => {}
    }
}

/// `dedupeSubagentBodies`, for a subagent's turn item or a repeat of its record.
pub fn dedupe_subagent(value: &mut Value, previous: &Value) {
    if value["prompt"].as_str().is_some_and(|p| !p.is_empty())
        && previous["prompt"] == value["prompt"]
    {
        value["prompt"] = json!("");
        value["promptOmitted"] = json!(true);
    }
    if !value["result"].is_null() && previous["result"] == value["result"] {
        value["result"] = Value::Null;
        value["resultOmitted"] = json!(true);
    }
}

fn take_rows(container: &mut Value, key: &str) -> Vec<Value> {
    match container.get_mut(key) {
        Some(Value::Array(rows)) => std::mem::take(rows),
        _ => Vec::new(),
    }
}

/// `dedupeSnapshotBodies`: local items only.
pub fn dedupe_bodies(projection: &mut Value) {
    let mut visible = take_rows(projection, "visibleTurnItems");
    let mut items = take_rows(projection, "turnItems");
    let (messages, checkpoints, subagents) = (
        records(projection, "messages"),
        records(projection, "checkpoints"),
        records(projection, "subagents"),
    );
    let record = |list: &'static str, id: &str| {
        let records = match list {
            "messages" => &messages,
            "checkpoints" => &checkpoints,
            _ => &subagents,
        };
        records.get(id).copied()
    };
    for row in &mut visible {
        if is_local(projection, row) {
            dedupe_item(&mut row["item"], &record);
        }
    }
    for item in &mut items {
        dedupe_item(item, &record);
    }
    drop((messages, checkpoints, subagents));
    projection["visibleTurnItems"] = Value::Array(visible);
    projection["turnItems"] = Value::Array(items);
}

/// `omitLocalVisibleTurnItems`: drops the leading `turnItems` the local visible rows already
/// carry. Node compares objects by identity, which its wire projection keeps for one item in both
/// lists; equal values stand in for that here. `false` when nothing could be omitted.
pub fn omit_local_visible(projection: &mut Value) -> bool {
    let empty = Vec::new();
    let items = projection["turnItems"].as_array().unwrap_or(&empty);
    let mut omitted = 0;
    for row in projection["visibleTurnItems"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if !is_local(projection, row) {
            continue;
        }
        if items.get(omitted) != Some(&row["item"]) {
            return false;
        }
        omitted += 1;
    }
    if omitted == 0 {
        return false;
    }
    if let Some(items) = projection["turnItems"].as_array_mut() {
        items.drain(..omitted);
    }
    true
}

fn is_id_key(key: &str) -> bool {
    key == "id" || key.ends_with("Id")
}

fn refer(value: &mut Value, ids: &mut Vec<Value>, index: &mut HashMap<String, usize>) {
    let key = match value {
        Value::String(text) => format!("s{text}"),
        Value::Number(number) => format!("n{number}"),
        _ => return,
    };
    let position = *index.entry(key).or_insert_with(|| {
        ids.push(value.take());
        ids.len() - 1
    });
    *value = json!(position);
}

fn intern_record(
    record: &mut Map<String, Value>,
    ids: &mut Vec<Value>,
    index: &mut HashMap<String, usize>,
) {
    for (key, value) in record {
        if is_id_key(key) {
            refer(value, ids, index);
        } else if key.ends_with("Ids")
            && let Some(list) = value.as_array_mut()
        {
            for entry in list {
                refer(entry, ids, index);
            }
        } else if key == "item"
            && let Some(item) = value.as_object_mut()
        {
            intern_record(item, ids, index);
        }
    }
}

/// `internRecordIds` for a container: each record (array element, object, or `item`) has its
/// `id`, `*Id` and `*Ids` values replaced by places in the returned table.
pub fn intern_ids(container: &mut Value) -> Vec<Value> {
    let mut ids = Vec::new();
    let mut index = HashMap::new();
    for (_, value) in container.as_object_mut().into_iter().flatten() {
        match value {
            Value::Array(list) => {
                for record in list.iter_mut().filter_map(Value::as_object_mut) {
                    intern_record(record, &mut ids, &mut index);
                }
            }
            Value::Object(record) => intern_record(record, &mut ids, &mut index),
            _ => {}
        }
    }
    ids
}

/// What the reader of a bounded snapshot opted into.
#[derive(Clone, Copy)]
pub struct Compactions {
    pub bodies: bool,
    pub dedupe: bool,
    pub turn_items: bool,
    pub ids: bool,
}

/// `boundedSnapshotResponseFields` as a stream's snapshot item, its ids not yet interned.
pub fn bounded_snapshot(
    bounded: super::paging::Bounded,
    sequence: i64,
    compactions: Compactions,
) -> Value {
    let mut projection = bounded.projection;
    if compactions.bodies {
        crate::orchestration::wire_compact::compact_projection(&mut projection);
    }
    if compactions.dedupe {
        dedupe_bodies(&mut projection);
    }
    let omitted = compactions.turn_items && omit_local_visible(&mut projection);
    let mut snapshot = json!({
        "kind": "snapshot",
        "snapshotSequence": sequence,
        "projection": null,
        "historyCursor": bounded.history_cursor,
        "hasMoreHistory": bounded.has_more_history,
        "latestLocalTurnOrdinal": bounded.latest_local_turn_ordinal,
    });
    snapshot["projection"] = projection;
    if omitted {
        snapshot["turnItemsOmitLocalVisible"] = json!(true);
    }
    if compactions.ids {
        snapshot["idTable"] = json!(true);
    }
    snapshot
}

/// `dedupeHistoryPageBodies`.
pub fn dedupe_history_page(page: &mut Value) {
    let mut items = take_rows(page, "items");
    let (messages, subagents) = (records(page, "messages"), records(page, "subagents"));
    for row in &mut items {
        dedupe_item(&mut row["item"], &|list, id| match list {
            "messages" => messages.get(id).copied(),
            "subagents" => subagents.get(id).copied(),
            _ => None,
        });
    }
    drop((messages, subagents));
    page["items"] = Value::Array(items);
}

/// The `withRecordIdTable` encoder for a value whose records sit under `key` (or at the top when
/// `None`): the `idTable` marker goes, the interned records and `ids` come in.
pub fn encode_id_table(mut value: Value, key: Option<&str>) -> Value {
    let Some(object) = value.as_object_mut() else {
        return value;
    };
    if object.remove("idTable") != Some(json!(true)) {
        return value;
    }
    let ids = match key {
        None => intern_ids(&mut value),
        Some(key) if value[key].is_object() => intern_ids(&mut value[key]),
        Some(_) => return value,
    };
    value["ids"] = Value::Array(ids);
    value
}

/// `expandRecordIds`: undoes [`intern_ids`] on a value read from another server.
pub fn expand_ids(container: &mut Value, ids: &[Value]) {
    fn resolve(value: &mut Value, ids: &[Value]) {
        if let Some(at) = value.as_u64() {
            *value = usize::try_from(at)
                .ok()
                .and_then(|at| ids.get(at))
                .cloned()
                .unwrap_or(Value::Null);
        }
    }
    fn record(value: &mut Value, ids: &[Value]) {
        for (key, value) in value.as_object_mut().into_iter().flatten() {
            if is_id_key(key) {
                resolve(value, ids);
            } else if key.ends_with("Ids")
                && let Some(list) = value.as_array_mut()
            {
                list.iter_mut().for_each(|entry| resolve(entry, ids));
            } else if key == "item" {
                record(value, ids);
            }
        }
    }
    for (_, value) in container.as_object_mut().into_iter().flatten() {
        match value {
            Value::Array(list) => list.iter_mut().for_each(|entry| record(entry, ids)),
            value => record(value, ids),
        }
    }
}

/// The `withRecordIdTable` decoder for a value whose records sit under `key`, or at the top.
pub fn decode_id_table(value: &mut Value, key: Option<&str>) {
    let Some(Value::Array(ids)) = value
        .as_object_mut()
        .filter(|object| object.get("ids").is_some_and(Value::is_array))
        .and_then(|object| object.shift_remove("ids"))
    else {
        return;
    };
    match key {
        None => expand_ids(value, &ids),
        Some(key) => {
            if let Some(records) = value.get_mut(key) {
                expand_ids(records, &ids);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_intern_in_first_seen_order_and_strings_stay_apart_from_numbers() {
        let encoded = encode_id_table(
            json!({"kind": "snapshot", "idTable": true, "projection": {
                "thread": {"id": "t", "projectId": "p"},
                "turnItems": [{"id": "a", "threadId": "t", "item": {"runId": "r"}}, {"ordinal": 1, "id": 1}],
                "plans": [{"nodeIds": ["a", "x"]}],
            }}),
            Some("projection"),
        );
        assert_eq!(
            encoded,
            json!({"kind": "snapshot", "projection": {
                "thread": {"id": 0, "projectId": 1},
                "turnItems": [{"id": 2, "threadId": 0, "item": {"runId": 3}}, {"ordinal": 1, "id": 4}],
                "plans": [{"nodeIds": [2, 5]}],
            }, "ids": ["t", "p", "a", "r", 1, "x"]})
        );
    }
}
