//! `withLiveTextDeltas` (`ThreadStream.ts`): for a subscriber that sent `acceptTextDeltas`,
//! append-only updates of streaming messages, text turn items and proposed plans go out as
//! compact `text-delta` items, and a message update with its mirrored turn item update right
//! behind it as one. Offsets count UTF-16 code units, as the client's strings do.

use serde_json::{Map, Value, json};

/// `LIVE_TEXT_DELTA_MEMORY`: streaming records remembered per kind.
const MEMORY: usize = 32;

/// Records in insertion order; the oldest is forgotten past [`MEMORY`] (`rememberBounded`).
#[derive(Default)]
pub(super) struct Bounded(Vec<(String, Value)>);

impl Bounded {
    pub(super) fn get(&self, id: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(key, _)| key == id)
            .map(|(_, value)| value)
    }

    pub(super) fn remember(&mut self, id: &str, value: Value) {
        self.forget(id);
        self.0.push((id.to_owned(), value));
        if self.0.len() > MEMORY {
            self.0.remove(0);
        }
    }

    pub(super) fn forget(&mut self, id: &str) {
        self.0.retain(|(key, _)| key != id);
    }
}

/// One subscriber's encoder: replay, snapshot and live tail all pass through it.
#[derive(Default)]
pub struct Encoder {
    messages: Bounded,
    turn_items: Bounded,
    plans: Bounded,
}

struct Delta {
    offset: usize,
    chunk: String,
    done: bool,
    occurred_at: Value,
    updated_at: Value,
    next: Value,
}

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

fn key_count(value: &Value) -> usize {
    value.as_object().map_or(0, Map::len)
}

fn same_instant(left: &Value, right: &Value) -> bool {
    match (
        left.as_str()
            .and_then(|text| text.parse::<jiff::Timestamp>().ok()),
        right
            .as_str()
            .and_then(|text| text.parse::<jiff::Timestamp>().ok()),
    ) {
        (Some(left), Some(right)) => left.as_millisecond() == right.as_millisecond(),
        _ => left == right,
    }
}

fn same_nullable_instant(left: &Value, right: &Value) -> bool {
    match (left.is_null(), right.is_null()) {
        (true, true) => true,
        (false, false) => same_instant(left, right),
        _ => false,
    }
}

fn is_streamable_text_item(item: &Value) -> bool {
    matches!(
        text(item, "type"),
        "assistant_message" | "reasoning" | "proposed_plan"
    )
}

fn is_streamable_plan(plan: &Value) -> bool {
    text(plan, "kind") == "proposed_plan" && matches!(text(plan, "status"), "draft" | "active")
}

fn text_field(item: &Value) -> &'static str {
    if text(item, "type") == "proposed_plan" {
        "markdown"
    } else {
        "text"
    }
}

/// `previous` and `next` with `field` blanked and `overrides` copied from `next` onto `previous`.
fn same_except(
    previous: &Value,
    next: &Value,
    field: &str,
    from_next: &[&str],
    from_previous: &[&str],
) -> bool {
    let (Some(previous), Some(next)) = (previous.as_object(), next.as_object()) else {
        return false;
    };
    let mut left = previous.clone();
    let mut right = next.clone();
    left.insert(field.into(), json!(""));
    right.insert(field.into(), json!(""));
    for key in from_next {
        match next.get(*key) {
            Some(value) => {
                left.insert((*key).into(), value.clone());
            }
            None => {
                left.remove(*key);
            }
        }
    }
    for key in from_previous {
        match previous.get(*key) {
            Some(value) => {
                right.insert((*key).into(), value.clone());
            }
            None => {
                right.remove(*key);
            }
        }
    }
    left == right
}

/// `next` extends `previous` by appending: the appended text, or `None`.
fn appended(previous: &str, next: &str) -> Option<(usize, String)> {
    next.strip_prefix(previous)
        .map(|chunk| (previous.encode_utf16().count(), chunk.to_owned()))
}

fn match_message(previous: Option<&Value>, event: &Value) -> Option<Delta> {
    let previous = previous?;
    let next = &event["payload"];
    if previous["streaming"] != true
        || previous["id"] != next["id"]
        || previous["role"] != next["role"]
        || key_count(previous) != key_count(next)
        || !same_except(previous, next, "text", &["streaming"], &["updatedAt"])
    {
        return None;
    }
    let (offset, chunk) = appended(text(previous, "text"), text(next, "text"))?;
    Some(Delta {
        offset,
        chunk,
        done: next["streaming"] != true,
        occurred_at: event["occurredAt"].clone(),
        updated_at: next["updatedAt"].clone(),
        next: next.clone(),
    })
}

fn match_turn_item(previous: Option<&Value>, event: &Value) -> Option<Delta> {
    let previous = previous?;
    let next = &event["payload"];
    if !is_streamable_text_item(next)
        || previous["type"] != next["type"]
        || previous["streaming"] != true
        || previous["status"] != "running"
        || (next["type"] == "assistant_message" && next["textOmitted"] == true)
    {
        return None;
    }
    let done = if next["streaming"] == true {
        if next["status"] != "running"
            || !same_nullable_instant(&next["completedAt"], &previous["completedAt"])
        {
            return None;
        }
        false
    } else {
        if next["status"] != "completed"
            || next["completedAt"].is_null()
            || !same_instant(&next["completedAt"], &next["updatedAt"])
        {
            return None;
        }
        true
    };
    let field = text_field(next);
    let (offset, chunk) = appended(text(previous, field), text(next, field))?;
    if key_count(previous) != key_count(next)
        || !same_except(
            previous,
            next,
            field,
            &["streaming", "status", "completedAt"],
            &["updatedAt"],
        )
    {
        return None;
    }
    Some(Delta {
        offset,
        chunk,
        done,
        occurred_at: event["occurredAt"].clone(),
        updated_at: next["updatedAt"].clone(),
        next: next.clone(),
    })
}

fn match_plan(previous: Option<&Value>, event: &Value) -> Option<Delta> {
    let previous = previous?;
    let next = &event["payload"];
    if !is_streamable_plan(next)
        || previous["status"] != next["status"]
        || key_count(previous) != key_count(next)
        || !same_except(previous, next, "markdown", &[], &[])
    {
        return None;
    }
    let (offset, chunk) = appended(text(previous, "markdown"), text(next, "markdown"))?;
    Some(Delta {
        offset,
        chunk,
        done: false,
        occurred_at: event["occurredAt"].clone(),
        updated_at: Value::Null,
        next: next.clone(),
    })
}

fn delta_item(sequence: &Value, target: &str, id: &Value) -> Map<String, Value> {
    let mut item = Map::new();
    item.insert("kind".into(), json!("text-delta"));
    item.insert("sequence".into(), sequence.clone());
    item.insert("target".into(), json!(target));
    item.insert("id".into(), id.clone());
    item
}

fn push_text(item: &mut Map<String, Value>, delta: &Delta, occurred_at: &Value) {
    item.insert("offset".into(), json!(delta.offset));
    item.insert("chunk".into(), json!(delta.chunk));
    item.insert("occurredAt".into(), occurred_at.clone());
}

/// The update right behind `index` when it mirrors the record into a turn item of `item_type`
/// whose `link` field names `id`.
fn mirror<'a>(
    items: &'a [Value],
    index: usize,
    event: &Value,
    item_type: &str,
    link: &str,
) -> Option<&'a Value> {
    let next = items.get(index + 1)?;
    let mirrored = &next["event"];
    (next["kind"] == "event"
        && mirrored["type"] == "turn-item.updated"
        && mirrored["threadId"] == event["threadId"]
        && next["sequence"].as_i64() >= items[index]["sequence"].as_i64()
        && mirrored["payload"]["type"] == item_type
        && mirrored["payload"][link] == event["payload"]["id"])
        .then_some(next)
}

impl Encoder {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn record_message(&mut self, message: &Value) {
        let id = text(message, "id");
        if message["streaming"] == true {
            self.messages.remember(id, message.clone());
        } else {
            self.messages.forget(id);
        }
    }

    fn record_turn_item(&mut self, item: &Value) {
        let id = text(item, "id");
        if is_streamable_text_item(item)
            && item["streaming"] == true
            && item["status"] == "running"
            && !(item["type"] == "assistant_message" && item["textOmitted"] == true)
        {
            self.turn_items.remember(id, item.clone());
        } else {
            self.turn_items.forget(id);
        }
    }

    fn record_plan(&mut self, plan: &Value) {
        let id = text(plan, "id");
        if is_streamable_plan(plan) {
            self.plans.remember(id, plan.clone());
        } else {
            self.plans.forget(id);
        }
    }

    fn seed(&mut self, snapshot: &Value) {
        self.clear();
        let projection = &snapshot["projection"];
        let rows = |key: &str| projection[key].as_array().cloned().unwrap_or_default();
        for message in rows("messages") {
            if message["streaming"] == true {
                self.messages
                    .remember(text(&message, "id"), message.clone());
            }
        }
        for plan in rows("plans") {
            if is_streamable_plan(&plan) {
                self.plans.remember(text(&plan, "id"), plan.clone());
            }
        }
        let mut items = rows("turnItems");
        // The snapshot can leave these rows out of `turnItems`; the client puts them back.
        if snapshot["turnItemsOmitLocalVisible"] == true {
            let local = |row: &Value| {
                row["visibility"] == "local" || row["sourceThreadId"] == projection["thread"]["id"]
            };
            items.extend(
                rows("visibleTurnItems")
                    .iter()
                    .filter(|row| local(row))
                    .map(|row| row["item"].clone()),
            );
        }
        for mut item in items {
            if !is_streamable_text_item(&item)
                || item["streaming"] != true
                || item["status"] != "running"
            {
                continue;
            }
            // A blanked mirror counts from the message text the client restores.
            if item["type"] == "assistant_message" && item["textOmitted"] == true {
                let messages = projection["messages"].as_array().into_iter().flatten();
                let Some(message) = messages
                    .into_iter()
                    .find(|message| message["id"] == item["messageId"])
                else {
                    continue;
                };
                item["text"] = message["text"].clone();
                if let Some(object) = item.as_object_mut() {
                    object.shift_remove("textOmitted");
                }
            }
            self.turn_items.remember(text(&item, "id"), item.clone());
        }
    }

    /// One delivered batch, with its streaming updates replaced by deltas.
    pub fn encode(&mut self, items: Vec<Value>) -> Vec<Value> {
        let mut out = Vec::with_capacity(items.len());
        let mut index = 0;
        while index < items.len() {
            let item = &items[index];
            index += 1;
            if item["kind"] == "snapshot" {
                self.seed(item);
                out.push(item.clone());
                continue;
            }
            if item["kind"] != "event" {
                out.push(item.clone());
                continue;
            }
            let event = &item["event"];
            match event["type"].as_str() {
                Some("thread.deleted") => {
                    self.clear();
                    out.push(item.clone());
                }
                Some("message.updated") => {
                    let Some(matched) =
                        match_message(self.messages.get(text(&event["payload"], "id")), event)
                    else {
                        self.record_message(&event["payload"]);
                        out.push(item.clone());
                        continue;
                    };
                    let fused = mirror(&items, index - 1, event, "assistant_message", "messageId")
                        .and_then(|next| {
                            let mirrored = &next["event"];
                            let id = text(&mirrored["payload"], "id");
                            match_turn_item(self.turn_items.get(id), mirrored)
                                .filter(|m| {
                                    m.offset == matched.offset
                                        && m.chunk == matched.chunk
                                        && m.done == matched.done
                                })
                                .map(|m| (next, m))
                        });
                    self.record_message(&matched.next);
                    let delta = match fused {
                        Some((next, mirrored)) => {
                            self.record_turn_item(&mirrored.next);
                            index += 1;
                            let mut delta =
                                delta_item(&next["sequence"], "message", &matched.next["id"]);
                            delta.insert("mirrorItemId".into(), mirrored.next["id"].clone());
                            push_text(&mut delta, &matched, &mirrored.occurred_at);
                            if !same_instant(&matched.updated_at, &mirrored.occurred_at) {
                                delta.insert("updatedAt".into(), matched.updated_at.clone());
                            }
                            if !same_instant(&mirrored.updated_at, &matched.updated_at) {
                                delta.insert("mirrorUpdatedAt".into(), mirrored.updated_at.clone());
                            }
                            delta
                        }
                        None => {
                            let mut delta =
                                delta_item(&item["sequence"], "message", &matched.next["id"]);
                            push_text(&mut delta, &matched, &matched.occurred_at);
                            if !same_instant(&matched.updated_at, &matched.occurred_at) {
                                delta.insert("updatedAt".into(), matched.updated_at.clone());
                            }
                            delta
                        }
                    };
                    let mut delta = delta;
                    if matched.done {
                        delta.insert("done".into(), json!(true));
                    }
                    out.push(Value::Object(delta));
                }
                Some("plan.updated") => {
                    let Some(matched) =
                        match_plan(self.plans.get(text(&event["payload"], "id")), event)
                    else {
                        self.record_plan(&event["payload"]);
                        out.push(item.clone());
                        continue;
                    };
                    let fused = mirror(&items, index - 1, event, "proposed_plan", "planId")
                        .and_then(|next| {
                            let mirrored = &next["event"];
                            let id = text(&mirrored["payload"], "id");
                            match_turn_item(self.turn_items.get(id), mirrored)
                                .filter(|m| {
                                    !m.done
                                        && m.offset == matched.offset
                                        && m.chunk == matched.chunk
                                })
                                .map(|m| (next, m))
                        });
                    self.record_plan(&matched.next);
                    let delta = match fused {
                        Some((next, mirrored)) => {
                            self.record_turn_item(&mirrored.next);
                            index += 1;
                            let mut delta =
                                delta_item(&next["sequence"], "plan", &matched.next["id"]);
                            delta.insert("mirrorItemId".into(), mirrored.next["id"].clone());
                            push_text(&mut delta, &matched, &mirrored.occurred_at);
                            if !same_instant(&mirrored.updated_at, &mirrored.occurred_at) {
                                delta.insert("mirrorUpdatedAt".into(), mirrored.updated_at.clone());
                            }
                            delta
                        }
                        None => {
                            let mut delta =
                                delta_item(&item["sequence"], "plan", &matched.next["id"]);
                            push_text(&mut delta, &matched, &matched.occurred_at);
                            delta
                        }
                    };
                    out.push(Value::Object(delta));
                }
                Some("turn-item.updated") => {
                    let Some(matched) =
                        match_turn_item(self.turn_items.get(text(&event["payload"], "id")), event)
                    else {
                        self.record_turn_item(&event["payload"]);
                        out.push(item.clone());
                        continue;
                    };
                    self.record_turn_item(&matched.next);
                    let mut delta = delta_item(&item["sequence"], "turn-item", &matched.next["id"]);
                    push_text(&mut delta, &matched, &matched.occurred_at);
                    if !same_instant(&matched.updated_at, &matched.occurred_at) {
                        delta.insert("updatedAt".into(), matched.updated_at.clone());
                    }
                    if matched.done {
                        delta.insert("done".into(), json!(true));
                    }
                    out.push(Value::Object(delta));
                }
                _ => out.push(item.clone()),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(sequence: i64, kind: &str, payload: Value) -> Value {
        json!({"kind": "event", "sequence": sequence, "event": {
            "threadId": "t", "occurredAt": "2026-01-01T00:00:00.000Z", "type": kind, "payload": payload}})
    }

    fn message(text: &str, streaming: bool) -> Value {
        json!({"id": "m", "role": "assistant", "text": text, "streaming": streaming,
            "updatedAt": "2026-01-01T00:00:00.000Z"})
    }

    #[test]
    fn appended_message_text_goes_out_as_a_delta() {
        let mut encoder = Encoder::default();
        let first = encoder.encode(vec![event(1, "message.updated", message("Hé", true))]);
        assert_eq!(first[0]["kind"], "event");
        let second = encoder.encode(vec![event(
            2,
            "message.updated",
            message("Hé there", false),
        )]);
        assert_eq!(
            second[0],
            json!({"kind": "text-delta", "sequence": 2, "target": "message", "id": "m",
                "offset": 2, "chunk": " there", "occurredAt": "2026-01-01T00:00:00.000Z", "done": true})
        );
        // The finished message is forgotten: a later rewrite goes out whole.
        let third = encoder.encode(vec![event(
            3,
            "message.updated",
            message("Hé there!", false),
        )]);
        assert_eq!(third[0]["kind"], "event");
    }

    #[test]
    fn delta_carries_updated_at_only_when_it_differs_from_the_event() {
        let mut encoder = Encoder::default();
        encoder.encode(vec![event(1, "message.updated", message("a", true))]);
        let mut next = message("ab", true);
        next["updatedAt"] = json!("2025-12-31T23:59:59.998Z");
        let out = encoder.encode(vec![event(2, "message.updated", next)]);
        assert_eq!(out[0]["kind"], "text-delta");
        assert_eq!(out[0]["updatedAt"], "2025-12-31T23:59:59.998Z");
    }
}
