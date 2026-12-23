//! `t3 trace summary` (`cli/trace.ts`): counts, rates and latency of the spans in the local
//! server trace file.

use std::collections::HashMap;

use serde_json::Value;

use crate::config::ServerConfig;
use crate::host::telemetry::trace::{rotated_trace_paths, stream_lines};
use crate::time::format_iso;

use super::output::fixed;
use super::parser::Args;
use super::{Failure, Outcome};

/// The range of a JavaScript date.
const MAX_DATE_MS: f64 = 8.64e15;
const NANOS_PER_MS: i128 = 1_000_000;

struct Span {
    name: String,
    duration_ms: f64,
    end_nanos: i128,
    interrupted: bool,
    failed: bool,
}

/// `decodeTraceSpanLine`: `None` for a line that is no span with a time.
fn decode(line: &str) -> Option<Span> {
    let span: Value = serde_json::from_str(line).ok()?;
    let span = span.as_object()?;
    // An absent part is fine; one of another shape is not.
    let part = |key: &str| match span.get(key) {
        None => Some(&Value::Null),
        Some(part) => part.is_object().then_some(part),
    };
    let word = |of: &Value, key: &str| match of.get(key) {
        None => Some(String::new()),
        Some(word) => word.as_str().map(str::to_owned),
    };
    let (exit, status) = (part("exit")?, part("status")?);
    let exit = if exit.is_null() {
        String::new()
    } else {
        exit["_tag"].as_str()?.to_owned()
    };
    let (code, message) = (word(status, "code")?, word(status, "message")?);
    let fiber_interrupted = part("attributes")?["effect.fiber.interrupted"] == true;
    let end = span.get("endTimeUnixNano")?.as_str()?;
    let end_nanos = match end.parse::<i128>() {
        Ok(end) => end,
        Err(_) => end
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|end| end.is_finite())?
            .round() as i128,
    };
    if (end_nanos as f64 / 1e6).abs() > MAX_DATE_MS {
        return None;
    }
    Some(Span {
        name: span.get("name")?.as_str()?.to_owned(),
        duration_ms: span.get("durationMs")?.as_f64()?,
        end_nanos,
        interrupted: exit == "Interrupted"
            || fiber_interrupted
            || (code == "1" && message == "Interrupted"),
        failed: exit == "Failure" || code == "2",
    })
}

#[derive(Default)]
struct Stats {
    durations: Vec<f64>,
    interrupted: usize,
    failed: usize,
}

#[derive(Default)]
struct Summary {
    since_nanos: Option<i128>,
    by_name: HashMap<String, Stats>,
    spans: usize,
    skipped: usize,
    ended: Option<(i128, i128)>,
}

impl Summary {
    fn add(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let Some(span) = decode(line) else {
            self.skipped += 1;
            return;
        };
        if self.since_nanos.is_some_and(|since| span.end_nanos < since) {
            return;
        }
        self.spans += 1;
        let (first, last) = self.ended.unwrap_or((span.end_nanos, span.end_nanos));
        self.ended = Some((first.min(span.end_nanos), last.max(span.end_nanos)));
        let stats = self.by_name.entry(span.name).or_default();
        stats.durations.push(span.duration_ms);
        stats.interrupted += usize::from(span.interrupted);
        stats.failed += usize::from(span.failed);
    }

    fn table(self, limit: usize) -> String {
        let (first, last) = self.ended.unwrap_or_default();
        let minutes = (last - first) as f64 / 6e10;
        let iso = |nanos: i128| {
            format_iso(i64::try_from(nanos.div_euclid(NANOS_PER_MS)).unwrap_or_default())
        };
        let minutes_shown = fixed(minutes, 1);
        let mut out = format!(
            "{} {} ended from {} to {} ({} min).\n",
            self.spans,
            if self.spans == 1 { "span" } else { "spans" },
            iso(first),
            iso(last),
            minutes_shown.strip_suffix(".0").unwrap_or(&minutes_shown)
        );
        if self.skipped > 0 {
            out.push_str(&skipped_lines(self.skipped));
            out.push('\n');
        }
        out.push('\n');
        let mut spans: Vec<(String, Stats)> = self.by_name.into_iter().collect();
        spans.sort_by(|(left, one), (right, other)| {
            let busier = other.durations.len().cmp(&one.durations.len());
            busier.then_with(|| crate::workspace::entries::locale_compare(left, right))
        });
        let hidden = spans.len().saturating_sub(limit);
        let header = [
            "span",
            "count",
            "/min",
            "p50",
            "p90",
            "max",
            "interrupted",
            "failed",
        ];
        let mut table = vec![header.map(str::to_owned)];
        for (name, mut stats) in spans.into_iter().take(limit) {
            stats.durations.sort_by(f64::total_cmp);
            let count = stats.durations.len();
            let percentile = |tenths: usize| {
                let rank = (count * tenths).div_ceil(10);
                duration(stats.durations[rank.saturating_sub(1)])
            };
            let rate = count as f64 / minutes;
            table.push([
                name,
                count.to_string(),
                if minutes <= 0.0 {
                    "-".to_owned()
                } else if rate < 0.1 {
                    "<0.1".to_owned()
                } else {
                    fixed(rate, 1)
                },
                percentile(5),
                percentile(9),
                percentile(10),
                stats.interrupted.to_string(),
                stats.failed.to_string(),
            ]);
        }
        let width = |text: &str| text.encode_utf16().count();
        let widths: [usize; 8] = std::array::from_fn(|column| {
            table
                .iter()
                .map(|row| width(&row[column]))
                .max()
                .unwrap_or(0)
        });
        let rows: Vec<String> = table
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .zip(widths)
                    .enumerate()
                    .map(|(column, (cell, wide))| {
                        let pad = " ".repeat(wide - width(cell));
                        if column == 0 {
                            format!("{cell}{pad}")
                        } else {
                            format!("{pad}{cell}")
                        }
                    })
                    .collect();
                cells.join("  ")
            })
            .collect();
        out.push_str(&rows.join("\n"));
        if hidden > 0 {
            let names = if hidden == 1 {
                "span name"
            } else {
                "span names"
            };
            out.push_str(&format!(
                "\n\n{hidden} more {names}. Use --limit to show more."
            ));
        }
        out
    }
}

fn duration(ms: f64) -> String {
    let round = |value: f64| (value + 0.5).floor();
    if round(ms) < 1_000.0 {
        format!("{}ms", round(ms))
    } else {
        format!("{}s", round(ms / 100.0) / 10.0)
    }
}

fn skipped_lines(count: usize) -> String {
    if count == 1 {
        "Skipped 1 line that is not a span.".to_owned()
    } else {
        format!("Skipped {count} lines that are not spans.")
    }
}

pub fn summary(args: &Args) -> Outcome {
    let text_variable = |name: &str| std::env::var(name).ok().filter(|text| !text.is_empty());
    let base_dir = ServerConfig::base_dir_from(args.owned("base-dir"))?;
    let path = text_variable("T3CODE_TRACE_FILE").unwrap_or_else(|| {
        let logs = base_dir.join("userdata").join("logs");
        logs.join("server.trace.ndjson")
            .to_string_lossy()
            .into_owned()
    });
    let max_files = match text_variable("T3CODE_TRACE_MAX_FILES") {
        None => 10.0,
        Some(text) => text
            .trim()
            .parse::<i64>()
            .map(|count| count as f64)
            .map_err(|_| crate::config::ConfigError::Variable {
                name: "T3CODE_TRACE_MAX_FILES".into(),
                expected: "Expected an integer".into(),
            })?,
    };
    let window = args.int("since");
    let mut summary = Summary {
        since_nanos: window.map(|window| i128::from(crate::time::now_ms() - window) * NANOS_PER_MS),
        ..Summary::default()
    };
    let mut found = false;
    let mut failures = Vec::new();
    for path in rotated_trace_paths(&path, max_files) {
        match stream_lines(&path, &mut |line| summary.add(line)) {
            Ok(present) => found |= present,
            Err(message) => failures.push(message),
        }
    }
    if summary.spans == 0
        && !found
        && let Some(message) = failures.first()
    {
        return Err(Failure::error("TraceFileReadError", message));
    }
    for message in failures {
        eprintln!("{message}");
    }
    if summary.spans > 0 {
        let limit = usize::try_from(args.int("limit").unwrap_or(25)).unwrap_or(usize::MAX);
        println!("{}", summary.table(limit));
        return Ok(());
    }
    let window = if window.is_some() {
        " in that window"
    } else {
        ""
    };
    let skipped = if summary.skipped > 0 {
        format!(" {}", skipped_lines(summary.skipped))
    } else {
        String::new()
    };
    println!("No spans found in {path} or its rotated files{window}.{skipped}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_as_javascript_prints_them() {
        assert_eq!(fixed(0.25, 1), "0.3");
        assert_eq!(fixed(0.15, 1), "0.1");
        assert_eq!(fixed(1.125, 2), "1.13");
        assert_eq!(duration(999.4), "999ms");
        assert_eq!(duration(999.5), "1s");
        assert_eq!(duration(12_345.0), "12.3s");
    }
}
