//! Pi sessions (`provider-pi/src/server/usage.ts`).

use std::sync::Arc;

use serde_json::{Value, json};

use super::claude::{parse_timestamp, token_count};
use super::js_json;
use super::reader::Interner;
use super::record::{Provider, Record, Speed, Totals};

pub const MARKERS: [&str; 2] = ["\"usage\"", "\"session\""];

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.is_empty())
}

/// `session` is the id of the session line read last.
pub fn parse_line(line: &str, session: &mut Arc<str>, strings: &mut Interner) -> Option<Record> {
    let entry: Value = serde_json::from_str(line).ok()?;
    let id = text(&entry, "id")?;
    let kind = entry["type"].as_str()?;
    if kind == "session" {
        *session = strings.intern(id);
        return None;
    }
    let stamp = entry["timestamp"].as_str()?;
    let message = &entry["message"];
    // Tool results and summaries name no model.
    let (source, named) = match kind {
        "message" if message["role"] == "assistant" => (message, true),
        "message" if message["role"] == "toolResult" => (message, false),
        "usage" => (&entry, true),
        "compaction" | "branch_summary" => (&entry, false),
        _ => return None,
    };
    let usage = Some(&source["usage"]).filter(|usage| usage.is_object())?;
    let cost = match usage.get("cost") {
        None => None,
        Some(cost) => Some(cost.as_object()?.get("total")?),
    };
    let rate_model = if named {
        text(source, "provider")?;
        let model = text(source, "model")?;
        match source.get("responseModel").filter(|_| kind == "message") {
            None => Some(model),
            Some(_) => Some(text(source, "responseModel")?),
        }
    } else {
        None
    };
    let model = rate_model.map_or_else(
        || "Tools/summaries".to_owned(),
        |model| {
            format!(
                "{}/{model}",
                source["provider"].as_str().unwrap_or_default()
            )
        },
    );
    let output = token_count(usage.get("output"));
    let totals = Totals {
        uncached_input: token_count(usage.get("input")),
        cached_input: token_count(usage.get("cacheRead")),
        cache_creation: token_count(usage.get("cacheWrite")),
        output,
        reasoning: output.min(token_count(usage.get("reasoning"))),
    };
    // Pi writes zero for rates it does not know, which the shared rates then estimate.
    let reported_cost_usd = cost
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost > 0.0);
    if totals.is_empty() && reported_cost_usd.is_none() {
        return None;
    }
    Some(Record {
        provider: Provider::Pi,
        timestamp_ms: parse_timestamp(entry.get("timestamp"))?,
        model: strings.intern(&model),
        rate_model: rate_model.map(|model| strings.intern(model)),
        session_id: session.clone(),
        totals,
        cache_creation_1h: 0,
        reported_cost_usd,
        speed: Speed::Standard,
        model_calls: None,
        unresolved_tier_turn: None,
        // A fork keeps ids and times; short random ids need the time and model to stay apart.
        dedupe_key: Some(js_json(&json!(["pi", id, stamp, model])).into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_a_tool_and_a_summary_count_under_their_session() {
        let mut session: Arc<str> = "".into();
        let mut strings = Interner::default();
        let mut read = |line: Value| parse_line(&line.to_string(), &mut session, &mut strings);
        assert!(read(json!({"type": "session", "id": "s1"})).is_none());
        let reply = read(json!({"type": "message", "id": "a", "timestamp": "2026-08-01T10:00:00Z",
            "message": {"role": "assistant", "provider": "anthropic", "model": "m", "responseModel": "m-2",
                "usage": {"input": 5, "output": 7, "cacheRead": 2, "reasoning": 9, "cost": {"total": 0}}}}))
        .unwrap();
        assert_eq!(&*reply.model, "anthropic/m-2");
        assert_eq!((&*reply.session_id, reply.totals.reasoning), ("s1", 7));
        assert_eq!(reply.reported_cost_usd, None);
        assert_eq!(
            reply.dedupe_key.as_deref(),
            Some("[\"pi\",\"a\",\"2026-08-01T10:00:00Z\",\"anthropic/m-2\"]")
        );
        let summary = json!({"type": "compaction", "id": "b", "timestamp": "2026-08-01T10:00:01Z",
            "usage": {"output": 1, "cost": {"total": 0.5}}});
        assert_eq!(&*read(summary).unwrap().model, "Tools/summaries");
        let empty = json!({"type": "usage", "id": "c", "timestamp": "2026-08-01T10:00:01Z",
            "provider": "p", "model": "m", "usage": {}});
        assert!(read(empty).is_none());
    }
}
