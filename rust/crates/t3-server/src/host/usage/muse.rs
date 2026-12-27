//! Muse Code sessions (`provider-muse/src/server/usage.ts`), and where they are, which only the
//! CLI itself says (`MuseUsageHome.ts`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use super::claude::token_count;
use super::js_json;
use super::reader::Interner;
use super::record::{Provider, Record, Speed, Totals};
use super::sources::Instance;
use crate::provider::muse_usage_home;
use crate::time::now_ms;

pub const MARKERS: [&str; 2] = ["\"model_completed\"", "\"automated_review_completed\""];
const STARTUP: Duration = Duration::from_secs(5);
const RETRY_MS: i64 = 30_000;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

pub fn parse_line(line: &str, strings: &mut Interner) -> Option<Record> {
    let entry: Value = serde_json::from_str(line).ok()?;
    let version = entry["payload_schema_version"].as_f64()?;
    if entry["schema_version"].as_f64() != Some(1.0)
        || entry["record_type"] != "event"
        || entry["payload_type"] != "runtime.session"
        || !matches!(version, 1.0 | 3.0)
        || entry["stream"]["kind"] != "session"
    {
        return None;
    }
    let text = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let (id, session) = (text(&entry["id"])?, text(&entry["stream"]["id"])?);
    let payload = &entry["payload"];
    let source = match payload.get("source_run_record_id") {
        None => id,
        Some(source) => text(source)?,
    };
    let event = &payload["event"];
    if !matches!(
        event["kind"].as_str(),
        Some("model_completed" | "automated_review_completed")
    ) {
        return None;
    }
    let model = text(&event["model"]).or_else(|| text(&event["model"]["model_id"]))?;
    let usage = Some(&event["usage"]).filter(|usage| usage.is_object())?;
    let recorded = entry["recorded_at"]
        .as_f64()
        .filter(|at| at.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(at))?;
    let count = |keys: &[&str]| {
        token_count(
            keys.iter()
                .find_map(|key| usage.get(*key).filter(|value| !value.is_null())),
        )
    };
    // The cache counters are part of the input, and reasoning part of the output.
    let input = count(&["input_tokens"]);
    let cached_input = input.min(count(&[
        "cache_read_tokens",
        "cached_input_tokens",
        "cached_tokens",
    ]));
    let cache_creation = (input - cached_input).min(count(&["cache_write_tokens"]));
    let output = count(&["output_tokens"]);
    let totals = Totals {
        uncached_input: input - cached_input - cache_creation,
        cached_input,
        cache_creation,
        output,
        reasoning: output.min(count(&["reasoning_tokens"])),
    };
    if totals.is_empty() {
        return None;
    }
    Some(Record {
        provider: Provider::Muse,
        timestamp_ms: (recorded / 1_000.0).trunc() as i64,
        model: strings.intern(&model),
        rate_model: None,
        session_id: strings.intern(&session),
        totals,
        cache_creation_1h: 0,
        reported_cost_usd: None,
        speed: Speed::Standard,
        model_calls: None,
        unresolved_tier_turn: None,
        // An envelope can be copied into another session; its source record names the request.
        dedupe_key: Some(js_json(&json!(["muse", source])).into()),
    })
}

/// When an installation was asked, and the home it named.
type Homes = HashMap<String, (i64, Option<String>)>;

/// A found home stays; an installation that did not answer is asked again after a while.
static HOMES: LazyLock<Mutex<Homes>> = LazyLock::new(Default::default);

fn homes() -> std::sync::MutexGuard<'static, Homes> {
    HOMES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The folder of session files of an instance.
pub async fn sessions_dir(instance: &Instance) -> Option<String> {
    let mut environment: Vec<(&String, &String)> = instance.environment.iter().collect();
    environment.sort();
    let key = json!([instance.config, environment]).to_string();
    let held = homes().get(&key).cloned();
    let home = match held {
        Some((_, Some(home))) => Some(home),
        Some((at, None)) if now_ms() - at < RETRY_MS => None,
        _ => {
            let home = muse_usage_home(instance.config.as_ref(), &instance.environment, STARTUP);
            let home = home.await;
            homes().insert(key, (now_ms(), home.clone()));
            home
        }
    }?;
    Some(crate::workspace::paths::join(&[&home, "sessions"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_reads_and_writes_are_taken_out_of_the_input() {
        let line = json!({"schema_version": 1, "record_type": "event", "payload_type": "runtime.session",
            "payload_schema_version": 3, "id": "e1", "recorded_at": 1_785_578_400_123_456_i64,
            "stream": {"kind": "session", "id": "s"},
            "payload": {"source_run_record_id": "r", "event": {"kind": "model_completed", "model": {"model_id": "muse-1"},
                "usage": {"input_tokens": 100, "cached_tokens": 60, "cache_write_tokens": 90, "output_tokens": 5}}}});
        let record = parse_line(&line.to_string(), &mut Interner::default()).unwrap();
        let totals = record.totals;
        assert_eq!(
            (
                totals.uncached_input,
                totals.cached_input,
                totals.cache_creation,
                totals.output
            ),
            (0, 60, 40, 5)
        );
        assert_eq!(record.timestamp_ms, 1_785_578_400_123);
        assert_eq!(record.dedupe_key.as_deref(), Some("[\"muse\",\"r\"]"));
    }
}
