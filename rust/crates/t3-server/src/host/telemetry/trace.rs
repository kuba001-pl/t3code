//! Local trace file diagnostics, as in `apps/server/src/diagnostics/TraceDiagnostics.ts`.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::{iso, js_trim, none, num, opt};

const DEFAULT_SLOW_SPAN_THRESHOLD_MS: f64 = 1_000.0;
const TOP_LIMIT: usize = 10;
const RECENT_LIMIT: usize = 20;
/// Max |epoch ms| a JS `Date` holds.
const MAX_DATE_MS: i128 = 8_640_000_000_000_000;

/// Streaming RPCs (`stream: true` in `packages/contracts/src/rpc.ts`).
const STREAMING_RPC_METHODS: &[&str] = &[
    "cloud.installRelayClient",
    "git.runStackedAction",
    "orchestration.searchThreadStream",
    "orchestration.subscribeCommandOutput",
    "orchestration.subscribePromptSuggestion",
    "orchestration.subscribeShell",
    "orchestration.subscribeThread",
    "peerLinks.subscribeThread",
    "provider.auth.subscribe",
    "provider.chatgpt.handoff.subscribe",
    "provider.install.subscribe",
    "pullRequests.subscribeLinkedThreadRefreshes",
    "pullRequests.subscribeRefreshes",
    "scheduledTasks.subscribe",
    "server.getDatabaseStorage",
    "server.getStorageCleanupReport",
    "server.updateServerWithProgress",
    "subscribeAuthAccess",
    "subscribeDeviceState",
    "subscribeDiscoveredLocalServers",
    "subscribeHtmlPreviewTheme",
    "subscribePreviewEvents",
    "subscribeProjectClones",
    "subscribeResourceTelemetry",
    "subscribeServerConfig",
    "subscribeServerLifecycle",
    "subscribeTerminalMetadata",
    "subscribeVcsBranch",
    "subscribeVcsStatus",
    "subscribeWorktreeSetup",
    "terminal.attach",
    "terminal.observe",
    "workflows.counts",
    "workflows.subscribe",
];

pub fn rotated_trace_paths(trace_file_path: &str, max_files: f64) -> Vec<String> {
    let backups = if max_files.is_finite() {
        max_files.floor().max(0.0) as usize
    } else {
        0
    };
    (0..backups)
        .map(|index| format!("{trace_file_path}.{}", backups - index))
        .chain(std::iter::once(trace_file_path.to_owned()))
        .collect()
}

fn string_value(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !js_trim(text).is_empty())
}

fn number_value(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|n| n.is_finite())
}

/// `BigInt(text) / 1_000_000n` as a valid `DateTime`, else `None`.
fn unix_nano_to_ms(value: Option<&Value>) -> Option<i64> {
    let text = js_trim(string_value(value)?);
    let (digits, radix, negative) =
        if let Some(rest) = text.strip_prefix("0x").or(text.strip_prefix("0X")) {
            (rest, 16, false)
        } else if let Some(rest) = text.strip_prefix("0o").or(text.strip_prefix("0O")) {
            (rest, 8, false)
        } else if let Some(rest) = text.strip_prefix("0b").or(text.strip_prefix("0B")) {
            (rest, 2, false)
        } else if let Some(rest) = text.strip_prefix('-') {
            (rest, 10, true)
        } else {
            (text.strip_prefix('+').unwrap_or(text), 10, false)
        };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    // Too large for i128 means far outside the `Date` range anyway.
    let nanos = i128::from_str_radix(digits, radix).ok()?;
    let millis = if negative { -nanos } else { nanos } / 1_000_000;
    (millis.abs() <= MAX_DATE_MS).then_some(millis as i64)
}

fn as_record(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// JS objects are records for `typeof === "object"`, arrays included; arrays have no named keys.
fn is_record(value: &Value) -> bool {
    value.is_object() || value.is_array()
}

#[derive(Clone)]
struct SpanItem {
    name: String,
    duration_ms: f64,
    ended_at: i64,
    trace_id: String,
    span_id: String,
}

#[derive(Clone)]
struct Failure {
    item: SpanItem,
    cause: String,
}

#[derive(Clone)]
struct LogEvent {
    span_name: String,
    level: String,
    message: String,
    seen_at: i64,
    trace_id: String,
    span_id: String,
}

struct FailureSummary {
    name: String,
    cause: String,
    count: u64,
    last_seen_at: i64,
    trace_id: String,
    span_id: String,
}

#[derive(Default)]
struct SpanSummary {
    count: u64,
    failure_count: u64,
    total_duration_ms: f64,
    max_duration_ms: f64,
}

/// `insertBounded`: keeps the first `limit` items ascending by `key` (stable, new ties go last).
fn insert_sorted<T>(items: &mut Vec<T>, item: T, limit: usize, key: impl Fn(&T) -> f64) {
    if items.len() >= limit && key(&item) >= key(&items[items.len() - 1]) {
        return;
    }
    items.push(item);
    items.sort_by(|a, b| {
        key(a)
            .partial_cmp(&key(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    items.truncate(limit);
}

pub struct Aggregator {
    slow_span_threshold_ms: f64,
    parse_error_count: u64,
    record_count: u64,
    failure_count: u64,
    interruption_count: u64,
    slow_span_count: u64,
    first_span_at: Option<i64>,
    last_span_at: Option<i64>,
    span_order: Vec<String>,
    spans: HashMap<String, SpanSummary>,
    failure_order: Vec<String>,
    failures: HashMap<String, FailureSummary>,
    latest_failures: Vec<Failure>,
    slowest_spans: Vec<SpanItem>,
    latest_logs: Vec<LogEvent>,
    log_level_counts: Vec<(String, u64)>,
}

impl Aggregator {
    pub fn new(slow_span_threshold_ms: f64) -> Self {
        Self {
            slow_span_threshold_ms,
            parse_error_count: 0,
            record_count: 0,
            failure_count: 0,
            interruption_count: 0,
            slow_span_count: 0,
            first_span_at: None,
            last_span_at: None,
            span_order: Vec::new(),
            spans: HashMap::new(),
            failure_order: Vec::new(),
            failures: HashMap::new(),
            latest_failures: Vec::new(),
            slowest_spans: Vec::new(),
            latest_logs: Vec::new(),
            log_level_counts: Vec::new(),
        }
    }

    pub fn add_line(&mut self, line: &str) {
        if js_trim(line).is_empty() {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            self.parse_error_count += 1;
            return;
        };
        if !is_record(&parsed) {
            self.parse_error_count += 1;
            return;
        }
        let name = string_value(parsed.get("name"));
        let trace_id = string_value(parsed.get("traceId"));
        let span_id = string_value(parsed.get("spanId"));
        let duration_ms = number_value(parsed.get("durationMs"));
        let ended_at = unix_nano_to_ms(parsed.get("endTimeUnixNano"));
        let started_at = unix_nano_to_ms(parsed.get("startTimeUnixNano"));
        let (Some(name), Some(trace_id), Some(span_id), Some(duration_ms), Some(ended_at)) =
            (name, trace_id, span_id, duration_ms, ended_at)
        else {
            self.parse_error_count += 1;
            return;
        };

        self.record_count += 1;
        if let Some(started_at) = started_at
            && self.first_span_at.is_none_or(|first| started_at < first)
        {
            self.first_span_at = Some(started_at);
        }
        if self.last_span_at.is_none_or(|last| ended_at > last) {
            self.last_span_at = Some(ended_at);
        }

        let exit = parsed.get("exit");
        let exit_tag = as_record(exit).and_then(|exit| string_value(exit.get("_tag")));
        let empty = Map::new();
        let status = as_record(parsed.get("status")).unwrap_or(&empty);
        let attributes = as_record(parsed.get("attributes")).unwrap_or(&empty);
        let status_code = status.get("code").and_then(Value::as_str);
        let is_failure = exit_tag == Some("Failure") || status_code == Some("2");
        let is_interrupted = exit_tag == Some("Interrupted")
            || attributes.get("effect.fiber.interrupted") == Some(&Value::Bool(true))
            || (status_code == Some("1")
                && status.get("message").and_then(Value::as_str) == Some("Interrupted"));
        if is_failure {
            self.failure_count += 1;
        }
        if is_interrupted {
            self.interruption_count += 1;
        }

        if !self.spans.contains_key(name) {
            self.span_order.push(name.to_owned());
        }
        let summary = self.spans.entry(name.to_owned()).or_default();
        summary.count += 1;
        summary.total_duration_ms += duration_ms;
        summary.max_duration_ms = summary.max_duration_ms.max(duration_ms);
        if is_failure {
            summary.failure_count += 1;
        }

        let item = SpanItem {
            name: name.to_owned(),
            duration_ms,
            ended_at,
            trace_id: trace_id.to_owned(),
            span_id: span_id.to_owned(),
        };
        // A subscription's span lasts until the client unsubscribes, so its duration is not latency.
        let method = string_value(attributes.get("rpc.method")).unwrap_or("");
        let is_closed_subscription = is_interrupted && STREAMING_RPC_METHODS.contains(&method);
        if !is_closed_subscription {
            if duration_ms >= self.slow_span_threshold_ms {
                self.slow_span_count += 1;
            }
            insert_sorted(&mut self.slowest_spans, item.clone(), TOP_LIMIT, |s| {
                -s.duration_ms
            });
        }

        if is_failure {
            let cause = if exit_tag == Some("Failure") {
                as_record(exit)
                    .filter(|exit| exit.contains_key("cause"))
                    .map_or("Failure".to_owned(), |exit| {
                        string_value(exit.get("cause"))
                            .map_or("Failure".to_owned(), |c| js_trim(c).to_owned())
                    })
            } else {
                string_value(status.get("message"))
                    .map_or("Failure".to_owned(), |m| js_trim(m).to_owned())
            };
            insert_sorted(
                &mut self.latest_failures,
                Failure {
                    item: item.clone(),
                    cause: cause.clone(),
                },
                RECENT_LIMIT,
                |f| -(f.item.ended_at as f64),
            );
            let key = format!("{name}\0{cause}");
            match self.failures.get_mut(&key) {
                Some(existing) => {
                    existing.count += 1;
                    if ended_at > existing.last_seen_at {
                        existing.last_seen_at = ended_at;
                        existing.trace_id = trace_id.to_owned();
                        existing.span_id = span_id.to_owned();
                    }
                }
                None => {
                    self.failure_order.push(key.clone());
                    self.failures.insert(
                        key,
                        FailureSummary {
                            name: name.to_owned(),
                            cause,
                            count: 1,
                            last_seen_at: ended_at,
                            trace_id: trace_id.to_owned(),
                            span_id: span_id.to_owned(),
                        },
                    );
                }
            }
        }

        let Some(events) = parsed.get("events").and_then(Value::as_array) else {
            return;
        };
        for event in events.iter().filter(|event| is_record(event)) {
            let attributes = as_record(event.get("attributes")).unwrap_or(&empty);
            let Some(level) = string_value(attributes.get("effect.logLevel")) else {
                continue;
            };
            match self
                .log_level_counts
                .iter_mut()
                .find(|(known, _)| known == level)
            {
                Some((_, count)) => *count += 1,
                None => self.log_level_counts.push((level.to_owned(), 1)),
            }
            if !matches!(
                level.to_lowercase().as_str(),
                "warning" | "warn" | "error" | "fatal"
            ) {
                continue;
            }
            let seen_at = unix_nano_to_ms(event.get("timeUnixNano")).unwrap_or(ended_at);
            let message = string_value(event.get("name")).map_or("Log event", js_trim);
            insert_sorted(
                &mut self.latest_logs,
                LogEvent {
                    span_name: name.to_owned(),
                    level: level.to_owned(),
                    message: message.to_owned(),
                    seen_at,
                    trace_id: trace_id.to_owned(),
                    span_id: span_id.to_owned(),
                },
                RECENT_LIMIT,
                |log| -(log.seen_at as f64),
            );
        }
    }

    pub fn finish(
        self,
        header: Header<'_>,
        error: Option<(&str, String)>,
        partial_failure: bool,
    ) -> Value {
        let mut top: Vec<(&String, &SpanSummary)> = self
            .span_order
            .iter()
            .map(|name| (name, &self.spans[name]))
            .collect();
        top.sort_by(|(_, a), (_, b)| {
            b.count.cmp(&a.count).then(
                b.max_duration_ms
                    .partial_cmp(&a.max_duration_ms)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
        });
        let top: Vec<Value> = top
            .into_iter()
            .take(TOP_LIMIT)
            .map(|(name, span)| {
                json!({
                    "name": js_trim(name),
                    "count": span.count,
                    "failureCount": span.failure_count,
                    "totalDurationMs": num(span.total_duration_ms),
                    "averageDurationMs": num(if span.count > 0 {
                        span.total_duration_ms / span.count as f64
                    } else {
                        0.0
                    }),
                    "maxDurationMs": num(span.max_duration_ms),
                })
            })
            .collect();
        let mut common: Vec<&FailureSummary> = self
            .failure_order
            .iter()
            .map(|key| &self.failures[key])
            .collect();
        common.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then(b.last_seen_at.cmp(&a.last_seen_at))
        });
        let common: Vec<Value> = common
            .into_iter()
            .take(TOP_LIMIT)
            .map(|failure| {
                json!({
                    "name": js_trim(&failure.name),
                    "cause": js_trim(&failure.cause),
                    "count": failure.count,
                    "lastSeenAt": iso(failure.last_seen_at),
                    "traceId": js_trim(&failure.trace_id),
                    "spanId": js_trim(&failure.span_id),
                })
            })
            .collect();
        let occurrence = |item: &SpanItem| {
            json!({
                "name": js_trim(&item.name),
                "durationMs": num(item.duration_ms),
                "endedAt": iso(item.ended_at),
                "traceId": js_trim(&item.trace_id),
                "spanId": js_trim(&item.span_id),
            })
        };
        json!({
            "traceFilePath": header.trace_file_path,
            "scannedFilePaths": header.scanned_file_paths,
            "readAt": iso(header.read_at),
            "recordCount": self.record_count,
            "parseErrorCount": self.parse_error_count,
            "firstSpanAt": opt(self.first_span_at.map(iso)),
            "lastSpanAt": opt(self.last_span_at.map(iso)),
            "failureCount": self.failure_count,
            "interruptionCount": self.interruption_count,
            "slowSpanThresholdMs": num(self.slow_span_threshold_ms),
            "slowSpanCount": self.slow_span_count,
            "logLevelCounts": js_object(self.log_level_counts),
            "topSpansByCount": top,
            "slowestSpans": self.slowest_spans.iter().map(occurrence).collect::<Vec<_>>(),
            "commonFailures": common,
            "latestFailures": self.latest_failures.iter().map(|failure| json!({
                "name": js_trim(&failure.item.name),
                "cause": js_trim(&failure.cause),
                "durationMs": num(failure.item.duration_ms),
                "endedAt": iso(failure.item.ended_at),
                "traceId": js_trim(&failure.item.trace_id),
                "spanId": js_trim(&failure.item.span_id),
            })).collect::<Vec<_>>(),
            "latestWarningAndErrorLogs": self.latest_logs.iter().map(|log| json!({
                "spanName": js_trim(&log.span_name),
                "level": js_trim(&log.level),
                "message": js_trim(&log.message),
                "seenAt": iso(log.seen_at),
                "traceId": js_trim(&log.trace_id),
                "spanId": js_trim(&log.span_id),
            })).collect::<Vec<_>>(),
            "partialFailure": if partial_failure { super::some(true) } else { none() },
            "error": opt(error.map(|(kind, message)| json!({"kind": kind, "message": message}))),
        })
    }
}

/// A JS object's key order: array-index keys ascending, then the rest in insertion order.
fn js_object(entries: Vec<(String, u64)>) -> Value {
    let index = |key: &str| {
        key.parse::<u32>()
            .ok()
            .filter(|n| *n != u32::MAX && n.to_string() == key)
    };
    let (mut indexed, named): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .partition(|(key, _)| index(key).is_some());
    indexed.sort_by_key(|(key, _)| index(key));
    Value::Object(
        indexed
            .into_iter()
            .chain(named)
            .map(|(key, count)| (js_trim(&key).to_owned(), json!(count)))
            .collect(),
    )
}

pub struct Header<'a> {
    pub trace_file_path: &'a str,
    pub scanned_file_paths: &'a [String],
    pub read_at: i64,
}

/// Feeds each line of `path` to `on_line`; `Ok(false)` when the file is absent.
pub fn stream_lines(path: &str, on_line: &mut dyn FnMut(&str)) -> Result<bool, String> {
    let read_failed = || format!("Failed to read local trace file '{path}'.");
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(read_failed()),
    };
    let mut reader = std::io::BufReader::new(file);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) => return Ok(true),
            Ok(_) => {
                let text = String::from_utf8_lossy(&buffer);
                let line = text.strip_suffix('\n').unwrap_or(&text);
                on_line(line.strip_suffix('\r').unwrap_or(line));
            }
            Err(_) => return Err(read_failed()),
        }
    }
}

pub fn read_trace_diagnostics(trace_file_path: &Path, max_files: f64, read_at: i64) -> Value {
    let trace_file_path = trace_file_path.to_string_lossy().into_owned();
    let paths = rotated_trace_paths(&trace_file_path, max_files);
    let mut aggregator = Aggregator::new(DEFAULT_SLOW_SPAN_THRESHOLD_MS);
    let mut found = false;
    let mut read_failure = None;
    for path in &paths {
        match stream_lines(path, &mut |line| aggregator.add_line(line)) {
            Ok(present) => found |= present,
            Err(message) => {
                read_failure.get_or_insert(message);
            }
        }
    }
    let header = Header {
        trace_file_path: &trace_file_path,
        scanned_file_paths: &paths,
        read_at,
    };
    if !found {
        let error = match read_failure {
            Some(message) => ("trace-file-read-failed", message),
            None => (
                "trace-file-not-found",
                "No local trace files were found.".to_owned(),
            ),
        };
        return Aggregator::new(DEFAULT_SLOW_SPAN_THRESHOLD_MS).finish(header, Some(error), false);
    }
    let partial = read_failure.is_some();
    aggregator.finish(
        header,
        read_failure.map(|message| ("trace-file-read-failed", message)),
        partial,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(name: &str, duration_ms: f64, end_ms: i64, extra: Value) -> String {
        let mut record = json!({
            "name": name,
            "traceId": "t1",
            "spanId": format!("s-{end_ms}"),
            "durationMs": duration_ms,
            "startTimeUnixNano": format!("{}", (end_ms - duration_ms as i64) * 1_000_000),
            "endTimeUnixNano": format!("{}", end_ms * 1_000_000),
        });
        if let (Some(target), Some(extra)) = (record.as_object_mut(), extra.as_object()) {
            target.extend(extra.clone());
        }
        record.to_string()
    }

    fn header(paths: &[String]) -> Header<'_> {
        Header {
            trace_file_path: "/tmp/server.trace.ndjson",
            scanned_file_paths: paths,
            read_at: 0,
        }
    }

    #[test]
    fn rotates_backups_oldest_first() {
        assert_eq!(rotated_trace_paths("/a", 2.0), vec!["/a.2", "/a.1", "/a"]);
        assert_eq!(rotated_trace_paths("/a", -1.0), vec!["/a"]);
    }

    #[test]
    fn aggregates_spans_failures_and_logs() {
        let mut aggregator = Aggregator::new(1_000.0);
        aggregator.add_line(&span("a", 10.0, 1_000, json!({})));
        aggregator.add_line(&span("a", 2_000.0, 5_000, json!({})));
        aggregator.add_line(&span(
            "b",
            5.0,
            3_000,
            json!({"exit": {"_tag": "Failure", "cause": " boom "},
                "events": [{"name": "uh oh", "timeUnixNano": "2500000000",
                    "attributes": {"effect.logLevel": "Warning"}},
                    {"name": "fine", "attributes": {"effect.logLevel": "Info"}}]}),
        ));
        aggregator.add_line(&span(
            "subscribeServerConfig",
            90_000.0,
            9_000,
            json!({"attributes": {"rpc.method": "subscribeServerConfig", "effect.fiber.interrupted": true}}),
        ));
        aggregator.add_line("not json");
        aggregator.add_line("{\"name\":\"x\"}");
        aggregator.add_line("   ");
        let paths = vec!["/tmp/server.trace.ndjson".to_owned()];
        let result = aggregator.finish(header(&paths), None, false);
        assert_eq!(result["recordCount"], 4);
        assert_eq!(result["parseErrorCount"], 2);
        assert_eq!(result["failureCount"], 1);
        assert_eq!(result["interruptionCount"], 1);
        assert_eq!(result["slowSpanCount"], 1);
        assert_eq!(result["topSpansByCount"][0]["name"], "a");
        assert_eq!(result["topSpansByCount"][0]["averageDurationMs"], 1_005);
        assert_eq!(result["slowestSpans"][0]["name"], "a");
        assert_eq!(result["slowestSpans"].as_array().unwrap().len(), 3);
        assert_eq!(result["commonFailures"][0]["cause"], "boom");
        assert_eq!(
            result["latestFailures"][0]["endedAt"],
            "1970-01-01T00:00:03.000Z"
        );
        assert_eq!(result["logLevelCounts"], json!({"Warning": 1, "Info": 1}));
        assert_eq!(
            result["latestWarningAndErrorLogs"][0]["seenAt"],
            "1970-01-01T00:00:02.500Z"
        );
        assert_eq!(result["firstSpanAt"]["value"], "1969-12-31T23:58:39.000Z");
        assert_eq!(result["lastSpanAt"]["value"], "1970-01-01T00:00:09.000Z");
        assert_eq!(result["partialFailure"], none());
    }

    #[test]
    fn parses_unix_nanos_like_bigint() {
        assert_eq!(unix_nano_to_ms(Some(&json!(" 1500000 "))), Some(1));
        assert_eq!(unix_nano_to_ms(Some(&json!("-1500000"))), Some(-1));
        assert_eq!(unix_nano_to_ms(Some(&json!("0x0F4240"))), Some(1));
        assert_eq!(unix_nano_to_ms(Some(&json!("1.5"))), None);
        assert_eq!(unix_nano_to_ms(Some(&json!(15))), None);
        assert_eq!(unix_nano_to_ms(Some(&json!("9".repeat(30)))), None);
    }

    #[test]
    fn reports_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let result = read_trace_diagnostics(&dir.path().join("server.trace.ndjson"), 1.0, 0);
        assert_eq!(result["scannedFilePaths"].as_array().unwrap().len(), 2);
        assert_eq!(result["error"]["value"]["kind"], "trace-file-not-found");
        std::fs::write(
            dir.path().join("server.trace.ndjson.1"),
            span("a", 1.0, 1, json!({})) + "\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("server.trace.ndjson")).unwrap();
        let result = read_trace_diagnostics(&dir.path().join("server.trace.ndjson"), 1.0, 0);
        assert_eq!(result["recordCount"], 1);
        assert_eq!(result["partialFailure"]["value"], true);
        assert_eq!(result["error"]["value"]["kind"], "trace-file-read-failed");
    }

    #[test]
    fn orders_index_keys_first_like_js_objects() {
        let object = js_object(vec![("b".into(), 1), ("10".into(), 2), ("2".into(), 3)]);
        assert_eq!(
            object.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["2", "10", "b"]
        );
    }
}
