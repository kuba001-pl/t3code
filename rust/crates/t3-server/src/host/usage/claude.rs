//! Claude Code transcripts (`claudeUsage.ts`).

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::reader::Interner;
use super::record::{Provider, Record, Speed, Totals};

pub const USAGE_MARKER: &str = "\"usage\"";
const SYNTHETIC_MODEL: &str = "<synthetic>";

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<Value>,
    timestamp: Option<Value>,
    #[serde(rename = "requestId")]
    request_id: Option<Value>,
    #[serde(rename = "sessionId")]
    session_id: Option<Value>,
    #[serde(rename = "costUSD")]
    cost: Option<Value>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<Value>,
    model: Option<Value>,
    usage: Option<Value>,
}

pub fn token_count(value: Option<&Value>) -> i64 {
    match value.and_then(Value::as_f64) {
        Some(number) if number.is_finite() && number > 0.0 => number.trunc() as i64,
        _ => 0,
    }
}

pub fn parse_timestamp(value: Option<&Value>) -> Option<i64> {
    crate::time::parse_iso(value?.as_str()?)
}

fn cache_creation_1h(usage: &Value) -> i64 {
    let split = usage
        .get("cache_creation")
        .filter(|value| value.is_object());
    token_count(split.and_then(|split| split.get("ephemeral_1h_input_tokens")))
}

pub fn parse_line(line: &str, strings: &mut Interner) -> Vec<Record> {
    let Ok(parsed) = serde_json::from_str::<Line>(line) else {
        return Vec::new();
    };
    if parsed.kind.as_ref().and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    let Some(message) = parsed.message else {
        return Vec::new();
    };
    let Some(usage) = message.usage.filter(Value::is_object) else {
        return Vec::new();
    };
    let Some(timestamp_ms) = parse_timestamp(parsed.timestamp.as_ref()) else {
        return Vec::new();
    };
    let model = message.model.as_ref().and_then(Value::as_str).unwrap_or("");
    if model.is_empty() || model == SYNTHETIC_MODEL {
        return Vec::new();
    }
    let message_id = message.id.as_ref().and_then(Value::as_str);
    let request_id = parsed.request_id.as_ref().and_then(Value::as_str);
    let dedupe_key: Option<String> = if message_id.is_none() && request_id.is_none() {
        None
    } else {
        Some(format!(
            "{}:{}",
            message_id.unwrap_or(""),
            request_id.unwrap_or("")
        ))
    };
    let cost = parsed
        .cost
        .as_ref()
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite());
    let speed = if usage.get("speed").and_then(Value::as_str) == Some("fast") {
        Speed::Fast
    } else {
        Speed::Standard
    };
    let session = strings.intern(
        parsed
            .session_id
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let executor = Record {
        provider: Provider::Claude,
        timestamp_ms,
        model: strings.intern(model),
        rate_model: None,
        session_id: session.clone(),
        totals: Totals {
            uncached_input: token_count(usage.get("input_tokens")),
            cached_input: token_count(usage.get("cache_read_input_tokens")),
            cache_creation: token_count(usage.get("cache_creation_input_tokens")),
            output: token_count(usage.get("output_tokens")),
            reasoning: 0,
        },
        cache_creation_1h: cache_creation_1h(&usage),
        reported_cost_usd: cost,
        speed,
        model_calls: None,
        unresolved_tier_turn: None,
        dedupe_key: dedupe_key.as_deref().map(Arc::from),
    };
    let mut records = vec![executor];
    let iterations = usage
        .get("iterations")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    for (index, iteration) in iterations.iter().enumerate() {
        if !iteration.is_object()
            || iteration.get("type").and_then(Value::as_str) != Some("advisor_message")
        {
            continue;
        }
        let advisor_model = iteration.get("model").and_then(Value::as_str).unwrap_or("");
        if advisor_model.is_empty() || advisor_model == SYNTHETIC_MODEL {
            continue;
        }
        records.push(Record {
            provider: Provider::Claude,
            timestamp_ms,
            model: strings.intern(advisor_model),
            rate_model: None,
            session_id: session.clone(),
            totals: Totals {
                uncached_input: token_count(iteration.get("input_tokens")),
                cached_input: token_count(iteration.get("cache_read_input_tokens")),
                cache_creation: token_count(iteration.get("cache_creation_input_tokens")),
                output: token_count(iteration.get("output_tokens")),
                reasoning: 0,
            },
            cache_creation_1h: cache_creation_1h(iteration),
            reported_cost_usd: None,
            speed,
            model_calls: None,
            unresolved_tier_turn: None,
            dedupe_key: dedupe_key
                .as_ref()
                .map(|key| Arc::from(format!("{key}:advisor:{index}"))),
        });
    }
    records
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(value: Value) -> Vec<Record> {
        parse_line(&value.to_string(), &mut Interner::default())
    }

    fn assistant(usage: Value) -> Value {
        json!({
            "type": "assistant", "timestamp": "2026-08-01T10:00:00Z",
            "requestId": "req_1", "sessionId": "session-1", "costUSD": 0.5,
            "message": {"id": "msg_1", "model": "claude-fable-5", "usage": usage},
        })
    }

    #[test]
    fn reads_usage_channels_and_the_dedupe_key() {
        let records = parse(assistant(json!({
            "input_tokens": 10, "output_tokens": 20.9, "cache_read_input_tokens": 3,
            "cache_creation_input_tokens": 4, "speed": "fast",
            "cache_creation": {"ephemeral_1h_input_tokens": 2},
        })));
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.totals.uncached_input, 10);
        assert_eq!(record.totals.output, 20);
        assert_eq!(record.totals.cached_input, 3);
        assert_eq!(record.totals.cache_creation, 4);
        assert_eq!(record.cache_creation_1h, 2);
        assert_eq!(record.speed, Speed::Fast);
        assert_eq!(record.reported_cost_usd, Some(0.5));
        assert_eq!(record.dedupe_key.as_deref(), Some("msg_1:req_1"));
    }

    #[test]
    fn advisor_iterations_are_their_own_records() {
        let records = parse(assistant(json!({
            "input_tokens": 1, "output_tokens": 2,
            "iterations": [
                {"type": "message"},
                {"type": "advisor_message", "model": "claude-opus-5", "input_tokens": 7, "output_tokens": 8},
                {"type": "advisor_message", "model": "<synthetic>"},
            ],
        })));
        assert_eq!(records.len(), 2);
        assert_eq!(&*records[1].model, "claude-opus-5");
        assert_eq!(records[1].totals.uncached_input, 7);
        assert_eq!(
            records[1].dedupe_key.as_deref(),
            Some("msg_1:req_1:advisor:1")
        );
        assert_eq!(records[1].reported_cost_usd, None);
    }

    #[test]
    fn skips_synthetic_untimed_and_non_assistant_lines() {
        let mut synthetic = assistant(json!({"input_tokens": 1}));
        synthetic["message"]["model"] = json!("<synthetic>");
        assert!(parse(synthetic).is_empty());
        let mut untimed = assistant(json!({"input_tokens": 1}));
        untimed["timestamp"] = json!("nope");
        assert!(parse(untimed).is_empty());
        let mut user = assistant(json!({"input_tokens": 1}));
        user["type"] = json!("user");
        assert!(parse(user).is_empty());
        assert!(parse_line("{not json", &mut Interner::default()).is_empty());
    }
}
