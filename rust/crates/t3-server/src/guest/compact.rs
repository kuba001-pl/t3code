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
    item: &Value,
    record: &impl Fn(&'static str, &str) -> Option<&'a Value>,
) -> Value {
    let mut out = item.clone();
    match item["type"].as_str() {
        Some("user_message" | "assistant_message") => {
            let text = item["text"].as_str().unwrap_or_default();
            if !text.is_empty()
                && record("messages", &id_text(&item["messageId"]))
                    .is_some_and(|message| message["text"].as_str() == Some(text))
            {
                out["text"] = json!("");
                out["textOmitted"] = json!(true);
            }
        }
        Some("checkpoint") => {
            let files = &item["files"];
            if files.as_array().is_some_and(|files| !files.is_empty())
                && record("checkpoints", &id_text(&item["checkpointId"]))
                    .is_some_and(|checkpoint| &checkpoint["files"] == files)
            {
                out["files"] = json!([]);
                out["filesOmitted"] = json!(true);
            }
        }
        Some("subagent") => {
            if let Some(previous) = record("subagents", &id_text(&item["subagentId"])) {
                dedupe_subagent(&mut out, previous);
            }
        }
        _ => {}
    }
    out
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

/// `dedupeSnapshotBodies`: local items only, an item shared by both lists mapped once.
pub fn dedupe_bodies(projection: &mut Value) {
    let (messages, checkpoints, subagents) = (
        records(projection, "messages"),
        records(projection, "checkpoints"),
        records(projection, "subagents"),
    );
    let dedupe = |item: &Value| {
        dedupe_item(item, &|list, id| {
            let records = match list {
                "messages" => &messages,
                "checkpoints" => &checkpoints,
                _ => &subagents,
            };
            records.get(id).copied()
        })
    };
    let visible: Vec<Value> = projection["visibleTurnItems"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            if !is_local(projection, row) {
                return row.clone();
            }
            let mut row = row.clone();
            row["item"] = dedupe(&row["item"]);
            row
        })
        .collect();
    let items: Vec<Value> = projection["turnItems"]
        .as_array()
        .into_iter()
        .flatten()
        .map(dedupe)
        .collect();
    drop((messages, checkpoints, subagents));
    projection["visibleTurnItems"] = Value::Array(visible);
    projection["turnItems"] = Value::Array(items);
}

/// `omitLocalVisibleTurnItems`: drops the leading `turnItems` the local visible rows already
/// carry. Node compares objects by identity, which its wire projection keeps for one item in both
/// lists; equal values stand in for that here. `false` when nothing could be omitted.
pub fn omit_local_visible(projection: &mut Value) -> bool {
    let items = projection["turnItems"]
        .as_array()
        .cloned()
        .unwrap_or_default();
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
    projection["turnItems"] = Value::Array(items[omitted..].to_vec());
    true
}

fn is_id_key(key: &str) -> bool {
    key == "id" || key.ends_with("Id")
}

fn reference(value: &Value, ids: &mut Vec<Value>, index: &mut HashMap<String, usize>) -> Value {
    let key = match value {
        Value::String(text) => format!("s{text}"),
        Value::Number(number) => format!("n{number}"),
        other => return other.clone(),
    };
    let position = *index.entry(key).or_insert_with(|| {
        ids.push(value.clone());
        ids.len() - 1
    });
    json!(position)
}

fn intern_record(
    record: &Map<String, Value>,
    ids: &mut Vec<Value>,
    index: &mut HashMap<String, usize>,
) -> Value {
    let mut out = Map::new();
    for (key, value) in record {
        let mapped = if is_id_key(key) {
            reference(value, ids, index)
        } else if key.ends_with("Ids")
            && let Some(list) = value.as_array()
        {
            Value::Array(
                list.iter()
                    .map(|entry| reference(entry, ids, index))
                    .collect(),
            )
        } else if key == "item"
            && let Some(item) = value.as_object()
        {
            intern_record(item, ids, index)
        } else {
            value.clone()
        };
        out.insert(key.clone(), mapped);
    }
    Value::Object(out)
}

/// `internRecordIds` for a container: each record (array element, object, or `item`) has its
/// `id`, `*Id` and `*Ids` values replaced by places in the returned table.
pub fn intern_ids(container: &Value) -> (Value, Vec<Value>) {
    let mut ids = Vec::new();
    let mut index = HashMap::new();
    let mut out = Map::new();
    for (key, value) in container.as_object().into_iter().flatten() {
        let mapped = match value {
            Value::Array(list) => Value::Array(
                list.iter()
                    .map(|record| match record.as_object() {
                        Some(record) => intern_record(record, &mut ids, &mut index),
                        None => record.clone(),
                    })
                    .collect(),
            ),
            Value::Object(record) => intern_record(record, &mut ids, &mut index),
            other => other.clone(),
        };
        out.insert(key.clone(), mapped);
    }
    (Value::Object(out), ids)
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
        "projection": projection,
        "historyCursor": bounded.history_cursor,
        "hasMoreHistory": bounded.has_more_history,
        "latestLocalTurnOrdinal": bounded.latest_local_turn_ordinal,
    });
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
    let (messages, subagents) = (records(page, "messages"), records(page, "subagents"));
    let dedupe = |row: &Value| {
        let mut row = row.clone();
        row["item"] = dedupe_item(&row["item"], &|list, id| match list {
            "messages" => messages.get(id).copied(),
            "subagents" => subagents.get(id).copied(),
            _ => None,
        });
        row
    };
    let items: Vec<Value> = page["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(dedupe)
        .collect();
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
    match key {
        None => {
            let (mut interned, ids) = intern_ids(&value);
            interned["ids"] = Value::Array(ids);
            interned
        }
        Some(key) => {
            if !value[key].is_object() {
                return value;
            }
            let (interned, ids) = intern_ids(&value[key]);
            value[key] = interned;
            value["ids"] = Value::Array(ids);
            value
        }
    }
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
