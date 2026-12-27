//! `server.getUsageSummary` and `server.refreshUsageRates`: token and cost usage read from the
//! providers' own transcripts (`apps/server/src/usage/UsageService.ts`). Both need
//! `diagnostics:read`.
//!
//! Not ported: Antigravity, Cursor and the retired Grok reader, zstd-compressed transcripts, the persisted scan and summary
//! caches (parses are cached in memory only, so usage from deleted transcripts is not retained),
//! and provisional/`awaitRefresh` answers (every read scans).

mod aggregate;
mod claude;
mod codex;
mod muse;
mod opencode;
mod pi;
mod pricing;
mod rates;
mod reader;
mod record;
mod scan;
pub(super) mod sources;
mod tz;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use self::aggregate::{ModelFilter, Selector, canonical_filter};
use self::rates::Rates;
use self::record::{Provider, Speed};
use self::scan::{DirData, FileCache, Prices, Window};
use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::time::{format_iso, now_ms};
use crate::workspace::wire::{die, fail, require, success};

const SCOPE: &str = "diagnostics:read";
const CONTRACT_VERSION: i64 = 6;
const SUMMARY_CACHE_CAPACITY: usize = 16;

struct Service {
    rates: Arc<Rates>,
    files: Arc<FileCache>,
    summaries: Mutex<Vec<(String, Value, i64)>>,
    host_id: OnceLock<String>,
}

fn service(state: &SharedState) -> Arc<Service> {
    static SERVICES: OnceLock<Mutex<HashMap<PathBuf, Arc<Service>>>> = OnceLock::new();
    let mut services = SERVICES
        .get_or_init(Default::default)
        .lock()
        .expect("usage services");
    services
        .entry(state.config.state_dir.clone())
        .or_insert_with(|| {
            Arc::new(Service {
                rates: Rates::new(&state.config.state_dir),
                files: Arc::new(FileCache::default()),
                summaries: Mutex::new(Vec::new()),
                host_id: OnceLock::new(),
            })
        })
        .clone()
}

/// The identity sources carry: `T3CODE_HOST_ID`, else `usage-host-id` in the base directory,
/// created from the hostname on first use.
fn host_id(state: &SharedState, service: &Service) -> String {
    service
        .host_id
        .get_or_init(|| {
            if let Ok(explicit) = std::env::var("T3CODE_HOST_ID")
                && !explicit.trim().is_empty()
            {
                return explicit.trim().to_owned();
            }
            let hostname = crate::environment::hostname().unwrap_or_else(|| "localhost".into());
            let path = state.config.base_dir.join("usage-host-id");
            let contents = match std::fs::read_to_string(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let _ = std::fs::create_dir_all(&state.config.base_dir);
                    let created = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .and_then(|mut file| {
                            std::io::Write::write_all(&mut file, format!("{hostname}\n").as_bytes())
                        });
                    match created {
                        Ok(()) => std::fs::read_to_string(&path).ok(),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            std::fs::read_to_string(&path).ok()
                        }
                        Err(_) => None,
                    }
                }
                other => other.ok(),
            };
            contents
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or(hostname)
        })
        .clone()
}

struct Input {
    since_day: String,
    until_day: String,
    time_zone: String,
    resolution: Option<&'static str>,
    since_time: Option<String>,
    until_time: Option<String>,
    max_stale_ms: Option<i64>,
    filter: Option<ModelFilter>,
    if_revision: Option<String>,
}

/// A schema decode defect at `at` + `key`, in Effect's message form.
fn schema_error(message: &str, at: &str, key: &str) -> Reply {
    die(format!("{message}\n  at {at}[\"{key}\"]"))
}

fn non_blank(payload: &Value, at: &str, key: &str) -> Result<String, Reply> {
    match payload.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
        Some(Value::String(_)) => Err(schema_error("Expected a non-blank string", at, key)),
        Some(_) => Err(schema_error("Expected string", at, key)),
        None => Err(schema_error("Missing key", at, key)),
    }
}

fn optional_non_blank(payload: &Value, at: &str, key: &str) -> Result<Option<String>, Reply> {
    match payload.get(key) {
        None => Ok(None),
        Some(_) => non_blank(payload, at, key).map(Some),
    }
}

fn usage_day(payload: &Value, key: &str) -> Result<String, Reply> {
    let day = non_blank(payload, "", key)?;
    let bytes = day.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| {
            if index == 4 || index == 7 {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        });
    if shaped {
        Ok(day)
    } else {
        Err(schema_error(
            "Expected a string matching the RegExp ^\\d{4}-\\d{2}-\\d{2}$",
            "",
            key,
        ))
    }
}

fn selectors(filter: &Value, key: &str) -> Result<Option<Vec<Selector>>, Reply> {
    let Some(list) = filter.get(key) else {
        return Ok(None);
    };
    let at = "[\"modelFilter\"]";
    let Some(list) = list.as_array() else {
        return Err(schema_error("Expected array", at, key));
    };
    list.iter()
        .enumerate()
        .map(|(index, entry)| {
            let at = format!("{at}[\"{key}\"][{index}]");
            Ok(Selector {
                provider: optional_non_blank(entry, &at, "provider")?,
                model: non_blank(entry, &at, "model")?,
            })
        })
        .collect::<Result<Vec<_>, Reply>>()
        .map(Some)
}

fn decode_input(payload: &Value) -> Result<Input, Reply> {
    let since_day = usage_day(payload, "sinceDay")?;
    let until_day = usage_day(payload, "untilDay")?;
    let time_zone = non_blank(payload, "", "timeZone")?;
    let resolution = match payload.get("resolution") {
        None => None,
        Some(Value::String(value)) if value == "day" => Some("day"),
        Some(Value::String(value)) if value == "hour" => Some("hour"),
        Some(_) => {
            return Err(schema_error(
                "Expected \"day\" | \"hour\"",
                "",
                "resolution",
            ));
        }
    };
    let since_time = optional_non_blank(payload, "", "sinceTime")?;
    let until_time = optional_non_blank(payload, "", "untilTime")?;
    let max_stale_ms = match payload.get("maxStaleMs") {
        None => None,
        Some(value) => match value.as_f64() {
            Some(number) if number.fract() != 0.0 => {
                return Err(schema_error("Expected an integer", "", "maxStaleMs"));
            }
            Some(number) if number < 0.0 => {
                return Err(schema_error(
                    "Expected a value greater than or equal to 0",
                    "",
                    "maxStaleMs",
                ));
            }
            Some(number) => Some(number as i64),
            None => return Err(schema_error("Expected number", "", "maxStaleMs")),
        },
    };
    let filter = match payload.get("modelFilter") {
        None => None,
        Some(filter) => Some(ModelFilter {
            include: selectors(filter, "include")?,
            exclude: selectors(filter, "exclude")?,
        }),
    };
    Ok(Input {
        since_day,
        until_day,
        time_zone,
        resolution,
        since_time,
        until_time,
        max_stale_ms,
        filter: canonical_filter(filter),
        if_revision: optional_non_blank(payload, "", "ifRevision")?,
    })
}

fn read_error(reason: &str, detail: impl Into<String>) -> Reply {
    fail(json!({"_tag": "UsageReadError", "reason": reason, "detail": detail.into()}))
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    match tag {
        "server.getUsageSummary" => Some(get_summary(state, session, payload).await),
        "server.refreshUsageRates" => {
            if let Some(denied) = require(session, &[SCOPE]) {
                return Some(denied);
            }
            let service = service(state);
            service.rates.ensure(true).await;
            Some(success(service.rates.pricing()))
        }
        _ => None,
    }
}

async fn get_summary(state: &SharedState, session: &Session, payload: &Value) -> Reply {
    if let Some(denied) = require(session, &[SCOPE]) {
        return denied;
    }
    let input = match decode_input(payload) {
        Ok(input) => input,
        Err(reply) => return reply,
    };
    let service = service(state);
    let settings = state.host.settings.get();
    match read_summary(state, &service, &input, &settings).await {
        Ok(summary) => success(summary),
        Err(reply) => reply,
    }
}

fn setting<'a>(settings: &'a Map<String, Value>, key: &str) -> &'a Value {
    static EMPTY: Value = Value::Null;
    settings.get(key).unwrap_or(&EMPTY)
}

async fn read_summary(
    state: &SharedState,
    service: &Arc<Service>,
    input: &Input,
    settings: &Map<String, Value>,
) -> Result<Value, Reply> {
    if input.since_day > input.until_day {
        return Err(read_error(
            "invalidWindow",
            format!(
                "sinceDay '{}' is after untilDay '{}'",
                input.since_day, input.until_day
            ),
        ));
    }
    let hourly = if input.resolution == Some("hour") {
        Some(
            scan::hourly_window(input.since_time.as_deref(), input.until_time.as_deref())
                .map_err(|detail| read_error("invalidWindow", detail))?,
        )
    } else {
        None
    };
    let started = now_ms();
    if !scan::is_valid_day(&input.since_day) {
        return Err(read_error(
            "invalidWindow",
            format!("sinceDay '{}' is not a valid date", input.since_day),
        ));
    }

    let cache_key = json!([
        input.time_zone,
        input.since_day,
        input.until_day,
        input.resolution.unwrap_or("day"),
        input.since_time,
        input.until_time,
        input.filter.as_ref().map(ModelFilter::to_json),
        settings,
    ])
    .to_string();
    if let Some(max_stale) = input.max_stale_ms.filter(|max| *max > 0) {
        service.rates.ensure(false).await;
        let held = service.summaries.lock().expect("usage summaries");
        let rates_version = service.rates.snapshot().1;
        let key = format!("{cache_key}{rates_version}");
        if let Some((_, summary, scanned_at)) =
            held.iter().find(|(held_key, _, _)| *held_key == key)
            && started - scanned_at <= max_stale
        {
            let mut summary = summary.clone();
            summary["scanDurationMs"] = json!(0);
            return Ok(with_revision_check(summary, input));
        }
    }

    let window = Arc::new(Window {
        since_day: input.since_day.clone(),
        until_day: input.until_day.clone(),
        time_zone: input.time_zone.clone(),
        hourly,
        filter: input.filter.clone(),
    });
    service.rates.ensure(false).await;

    let mut muse_dirs = Vec::new();
    for instance in sources::muse_instances(settings) {
        muse_dirs.extend(muse::sessions_dir(&instance).await);
    }
    let scanned = {
        let (files, window, settings) = (service.files.clone(), window.clone(), settings.clone());
        tokio::task::spawn_blocking(move || scan::scan_dirs(&files, &settings, &muse_dirs, &window))
            .await
            .map_err(|_| read_error("scanFailed", "The usage scan stopped unexpectedly."))?
    };
    let mut scanned = scanned;
    resolve_codex_tiers(state, &mut scanned, &window).await;

    let aliases_json = setting(settings, "usageModelAliases").clone();
    let overrides_json = setting(settings, "usagePriceOverrides").clone();
    let models = scan::rate_models(
        &scanned,
        &aggregate::resolve_aliases(&aliases_json),
        &pricing::override_table(&overrides_json),
    );
    service.rates.refresh_for_unlisted(&models).await;
    let (table, rates_version) = service.rates.snapshot();
    let pricing = service.rates.pricing();

    let host = host_id(state, service);
    let outcome = {
        let window = window.clone();
        tokio::task::spawn_blocking(move || {
            let prices = Prices {
                rates: &table,
                overrides: &overrides_json,
                aliases: &aliases_json,
            };
            scan::aggregate(&scanned, &window, &prices, &host)
        })
        .await
        .map_err(|_| read_error("scanFailed", "The usage scan stopped unexpectedly."))?
    };

    let access_requests = {
        let settings = settings.clone();
        tokio::task::spawn_blocking(move || sources::access_requests(&settings))
            .await
            .unwrap_or_default()
    };
    let revision = revision(input, &outcome.buckets);
    let settled = access_requests.is_empty()
        && !outcome
            .sources
            .iter()
            .any(|source| matches!(source["status"].as_str(), Some("partial" | "failed")));
    let finished = now_ms();
    let mut summary = Map::new();
    summary.insert("contractVersion".into(), json!(CONTRACT_VERSION));
    summary.insert("readAt".into(), json!(format_iso(finished)));
    summary.insert("timeZone".into(), json!(input.time_zone));
    summary.insert("sinceDay".into(), json!(input.since_day));
    summary.insert("untilDay".into(), json!(input.until_day));
    summary.insert("buckets".into(), Value::Array(outcome.buckets));
    summary.insert("sources".into(), Value::Array(outcome.sources));
    summary.insert("pricing".into(), pricing);
    summary.insert("scanDurationMs".into(), json!((finished - started).max(0)));
    if let Some(filter) = &input.filter {
        summary.insert("modelFilter".into(), filter.to_json());
    }
    summary.insert("accessRequests".into(), Value::Array(access_requests));
    summary.insert("revision".into(), json!(revision));
    let summary = Value::Object(summary);

    if settled {
        let mut held = service.summaries.lock().expect("usage summaries");
        let key = format!("{cache_key}{rates_version}");
        held.retain(|(held_key, _, _)| *held_key != key);
        held.push((key, summary.clone(), started));
        if held.len() > SUMMARY_CACHE_CAPACITY {
            held.remove(0);
        }
    }
    Ok(with_revision_check(summary, input))
}

fn with_revision_check(mut summary: Value, input: &Input) -> Value {
    if let Some(requested) = &input.if_revision
        && summary["revision"].as_str() == Some(requested.as_str())
    {
        summary["buckets"] = json!([]);
        summary["notModified"] = json!(true);
    }
    summary
}

/// A digest of the request and its buckets, as `JSON.stringify` would write them.
fn revision(input: &Input, buckets: &[Value]) -> String {
    let payload = format!(
        "[{CONTRACT_VERSION},{},{},{},{},{},{},{},{}]",
        json!(input.time_zone),
        json!(input.since_day),
        json!(input.until_day),
        json!(input.resolution.unwrap_or("day")),
        json!(input.since_time),
        json!(input.until_time),
        input
            .filter
            .as_ref()
            .map_or_else(|| "null".to_owned(), |filter| js_json(&filter.to_json())),
        js_json(&Value::Array(buckets.to_vec())),
    );
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(payload.as_bytes()))
}

/// `JSON.stringify` of a value: JS number formatting, otherwise the compact JSON form.
pub fn js_json(value: &Value) -> String {
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(float) if number.is_f64() => js_number(float),
            _ => number.to_string(),
        },
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(js_json).collect::<Vec<_>>().join(",")
        ),
        Value::Object(entries) => format!(
            "{{{}}}",
            entries
                .iter()
                .map(|(key, value)| format!("{}:{}", json!(key), js_json(value)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => other.to_string(),
    }
}

/// ECMAScript `Number::toString`.
pub(crate) fn js_number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let negative = value < 0.0;
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digit_count = digits.len() as i32;
    let point = exponent + 1;
    let body = if digit_count <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - digit_count) as usize))
    } else if 0 < point && point <= 21 {
        format!(
            "{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let sign = if point - 1 < 0 { '-' } else { '+' };
        let power = (point - 1).abs();
        if digit_count == 1 {
            format!("{digits}e{sign}{power}")
        } else {
            format!("{}.{}e{sign}{power}", &digits[..1], &digits[1..])
        }
    };
    if negative { format!("-{body}") } else { body }
}

/// Codex rollouts without a thread-settings line carry no service tier; the tier the run was
/// started with is in the event log (`CodexUsageHistory`).
/// The thread id and selection JSON of a turn; none when two turns share an id.
type TurnRow = (Option<String>, Option<String>);

async fn resolve_codex_tiers(state: &SharedState, dirs: &mut [DirData], window: &Window) {
    let (start, end) = (window.start_ms(), window.end_ms());
    let mut pending: Vec<(usize, usize, usize)> = Vec::new();
    for (dir_index, dir) in dirs.iter().enumerate() {
        if dir.provider != Provider::Codex {
            continue;
        }
        for (file_index, file) in dir.files.iter().flatten().enumerate() {
            for (record_index, record) in file.records.iter().enumerate() {
                if record.unresolved_tier_turn.is_some()
                    && record.timestamp_ms >= start
                    && record.timestamp_ms < end
                {
                    pending.push((dir_index, file_index, record_index));
                }
            }
        }
    }
    if pending.is_empty() {
        return;
    }
    let turn_ids: Vec<String> = {
        let mut seen = HashSet::new();
        pending
            .iter()
            .filter_map(|(d, f, r)| {
                dirs[*d].files.as_ref()?[*f].records[*r]
                    .unresolved_tier_turn
                    .clone()
            })
            .filter(|turn| seen.insert(turn.clone()))
            .map(|turn| turn.to_string())
            .collect()
    };
    let turns_json = json!(turn_ids).to_string();
    let rows = state
        .read(move |connection| {
            let mut statement = connection.prepare(TIER_QUERY)?;
            statement
                .query_map([turns_json], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .unwrap_or_default();
    let mut by_turn: HashMap<String, Option<TurnRow>> = HashMap::new();
    for (thread, turn, selection) in rows {
        let duplicate = by_turn.contains_key(&turn);
        by_turn.insert(
            turn,
            if duplicate {
                None
            } else {
                Some((thread, selection))
            },
        );
    }
    for (dir_index, file_index, record_index) in pending {
        let Some(files) = dirs[dir_index].files.as_mut() else {
            continue;
        };
        let record = &mut files[file_index].records[record_index];
        let Some(turn) = record.unresolved_tier_turn.clone() else {
            continue;
        };
        let Some(Some((thread, selection))) = by_turn.get(turn.as_ref()) else {
            continue;
        };
        if thread.as_deref() != Some(record.session_id.as_ref()) {
            continue;
        }
        let Some(speed) = selection
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .and_then(|selection| tier_speed(&selection, &record.model))
        else {
            continue;
        };
        record.speed = speed;
        record.unresolved_tier_turn = None;
    }
}

fn tier_speed(selection: &Value, model: &str) -> Option<Speed> {
    if selection.get("model").and_then(Value::as_str) != Some(model) {
        return None;
    }
    let options = selection.get("options").and_then(Value::as_array);
    let option = |id: &str| {
        options
            .into_iter()
            .flatten()
            .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
            .and_then(|option| option.get("value"))
    };
    if option("serviceTier").is_some_and(|value| !value.is_string()) {
        return None;
    }
    let tier = option("serviceTier")
        .and_then(Value::as_str)
        .or_else(|| (option("fastMode").and_then(Value::as_bool) == Some(true)).then_some("fast"));
    match tier {
        Some("fast" | "priority") => Some(Speed::Fast),
        Some("ultrafast") => Some(Speed::Ultrafast),
        None | Some("default" | "standard") => Some(Speed::Standard),
        Some(_) => None,
    }
}

const TIER_QUERY: &str = "
SELECT json_extract(attempt.payload_json, '$.nativeThreadId') AS native_thread_id,
  json_extract(turn.payload_json, '$.nativeTurnRef.nativeId') AS native_turn_id,
  (
    SELECT json_extract(event.payload_json, '$.modelSelection')
    FROM orchestration_events AS event
    WHERE event.aggregate_kind = 'thread'
      AND event.application_event_version = 2
      AND event.stream_id = attempt.thread_id
      AND event.event_type = 'run.updated'
      AND json_extract(event.payload_json, '$.id') = attempt.run_id
      AND json_extract(event.payload_json, '$.activeAttemptId') = attempt.attempt_id
      AND json_extract(event.payload_json, '$.status') = 'running'
    ORDER BY event.sequence
    LIMIT 1
  ) AS selection_json
FROM orchestration_v2_projection_provider_turns AS turn
LEFT JOIN orchestration_v2_projection_run_attempts AS attempt
  ON attempt.attempt_id = turn.run_attempt_id
  AND attempt.thread_id = turn.thread_id
  AND attempt.provider_thread_id = turn.provider_thread_id
WHERE json_extract(turn.payload_json, '$.nativeTurnRef.driver') = 'codex'
  AND json_extract(turn.payload_json, '$.nativeTurnRef.nativeId') IN (
    SELECT value FROM json_each(?1)
  )";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_like_javascript() {
        for (value, expected) in [
            (0.1 + 0.2, "0.30000000000000004"),
            (1e-7, "1e-7"),
            (0.000001, "0.000001"),
            (1.5e-7, "1.5e-7"),
            (123456789.125, "123456789.125"),
            (1e21, "1e+21"),
            (1.2345e20, "123450000000000000000"),
            (-0.5, "-0.5"),
            (0.016875, "0.016875"),
        ] {
            assert_eq!(js_number(value), expected, "{value}");
        }
    }

    #[test]
    fn decodes_the_request() {
        let input = decode_input(&json!({
            "sinceDay": "2026-08-01", "untilDay": "2026-08-31", "timeZone": " UTC ",
            "resolution": "hour", "maxStaleMs": 5000,
            "modelFilter": {"exclude": [{"model": "b"}, {"provider": "claude", "model": "a"}, {"model": "b"}]},
        }))
        .ok()
        .expect("input");
        assert_eq!(input.time_zone, "UTC");
        assert_eq!(input.resolution, Some("hour"));
        assert_eq!(input.max_stale_ms, Some(5000));
        let filter = input.filter.expect("filter").to_json();
        assert_eq!(
            filter,
            json!({"exclude": [{"provider": "claude", "model": "a"}, {"model": "b"}]})
        );
        assert!(
            decode_input(
                &json!({"sinceDay": "2026-8-1", "untilDay": "2026-08-31", "timeZone": "UTC"})
            )
            .is_err()
        );
    }

    #[test]
    fn codex_service_tiers_come_from_the_run_selection() {
        let selection =
            |options: Value| json!({"instanceId": "codex", "model": "gpt-6", "options": options});
        assert_eq!(
            tier_speed(
                &selection(json!([{"id": "serviceTier", "value": "priority"}])),
                "gpt-6"
            ),
            Some(Speed::Fast)
        );
        assert_eq!(
            tier_speed(
                &selection(json!([{"id": "fastMode", "value": true}])),
                "gpt-6"
            ),
            Some(Speed::Fast)
        );
        assert_eq!(
            tier_speed(&selection(json!([])), "gpt-6"),
            Some(Speed::Standard)
        );
        assert_eq!(tier_speed(&selection(json!([])), "other"), None);
        assert_eq!(
            tier_speed(
                &selection(json!([{"id": "serviceTier", "value": 3}])),
                "gpt-6"
            ),
            None
        );
    }
}
