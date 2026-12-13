//! Bucketed history from the sidecar's retained snapshots, as in
//! `apps/server/src/resourceTelemetry/ResourceTelemetryHistory.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::model::{
    Counters, MAX_DELTA_INTERVAL_MS, MergeInput, MonitorSnapshot, ProcessState, TelemetryProcess,
    merge_processes, process_identity_key,
};
use super::{iso, num};

const MAX_HISTORY_WINDOW_MS: i64 = 60 * 60_000;

pub fn normalize_input(window_ms: i64, bucket_ms: i64) -> (i64, i64) {
    let window_ms = window_ms.clamp(1_000, MAX_HISTORY_WINDOW_MS);
    (window_ms, bucket_ms.clamp(1_000, window_ms))
}

pub struct HistoryInput<'a> {
    pub read_at_ms: i64,
    pub window_ms: i64,
    pub bucket_ms: i64,
    pub since_timestamp: Option<i64>,
    pub sample_interval_ms: u64,
    pub server_pid: i64,
    pub sidecar_pid: Option<i64>,
    pub snapshots: Vec<MonitorSnapshot>,
    pub health: &'a Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bucket {
    pub started_at: i64,
    pub ended_at: i64,
    pub avg_cpu_percent: f64,
    pub max_cpu_percent: f64,
    pub max_rss_bytes: f64,
    pub io_read_bytes: f64,
    pub io_write_bytes: f64,
    pub max_process_count: f64,
}

impl Bucket {
    fn to_json(&self) -> Value {
        json!({
            "startedAt": iso(self.started_at),
            "endedAt": iso(self.ended_at),
            "avgCpuPercent": num(self.avg_cpu_percent),
            "maxCpuPercent": num(self.max_cpu_percent),
            "maxRssBytes": num(self.max_rss_bytes),
            "ioReadBytes": num(self.io_read_bytes),
            "ioWriteBytes": num(self.io_write_bytes),
            "maxProcessCount": num(self.max_process_count),
        })
    }

    /// `ServerProcessResourceHistoryBucket`: no I/O columns.
    pub fn to_legacy_json(&self) -> Value {
        json!({
            "startedAt": iso(self.started_at),
            "endedAt": iso(self.ended_at),
            "avgCpuPercent": num(self.avg_cpu_percent),
            "maxCpuPercent": num(self.max_cpu_percent),
            "maxRssBytes": num(self.max_rss_bytes),
            "maxProcessCount": num(self.max_process_count),
        })
    }
}

#[derive(Clone, Debug)]
pub struct ProcessSummary {
    pub pid: i64,
    pub start_time_ms: i64,
    pub ppid: i64,
    pub depth: i64,
    pub name: String,
    pub command: String,
    pub category: &'static str,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub current_cpu_percent: f64,
    pub avg_cpu_percent: f64,
    pub max_cpu_percent: f64,
    pub cpu_time_ms: f64,
    pub current_rss_bytes: f64,
    pub peak_rss_bytes: f64,
    pub io_read_bytes: f64,
    pub io_write_bytes: f64,
    pub io_semantics: String,
    pub sample_count: usize,
}

impl ProcessSummary {
    fn to_json(&self) -> Value {
        json!({
            "identity": {"pid": self.pid, "startTimeMs": self.start_time_ms},
            "ppid": self.ppid,
            "depth": self.depth,
            "name": self.name,
            "command": self.command,
            "category": self.category,
            "firstSeenAt": iso(self.first_seen_at),
            "lastSeenAt": iso(self.last_seen_at),
            "currentCpuPercent": num(self.current_cpu_percent),
            "avgCpuPercent": num(self.avg_cpu_percent),
            "maxCpuPercent": num(self.max_cpu_percent),
            "cpuTimeMs": num(self.cpu_time_ms),
            "currentRssBytes": num(self.current_rss_bytes),
            "peakRssBytes": num(self.peak_rss_bytes),
            "ioReadBytes": num(self.io_read_bytes),
            "ioWriteBytes": num(self.io_write_bytes),
            "ioSemantics": self.io_semantics,
            "sampleCount": self.sample_count,
        })
    }
}

pub struct History {
    pub read_at_ms: i64,
    pub window_ms: i64,
    pub bucket_ms: i64,
    pub sample_interval_ms: u64,
    pub retained_sample_count: usize,
    pub buckets: Vec<Bucket>,
    pub legacy_backend_buckets: Vec<Bucket>,
    pub top_processes: Vec<ProcessSummary>,
    pub health: Value,
    pub incremental: bool,
}

impl History {
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "readAt": iso(self.read_at_ms),
            "windowMs": self.window_ms,
            "bucketMs": self.bucket_ms,
            "sampleIntervalMs": self.sample_interval_ms,
            "retainedSampleCount": self.retained_sample_count,
            "buckets": self.buckets.iter().map(Bucket::to_json).collect::<Vec<_>>(),
            "topProcesses": self.top_processes.iter().map(ProcessSummary::to_json).collect::<Vec<_>>(),
            "health": self.health,
        });
        if self.incremental {
            out["incremental"] = json!(true);
        }
        out
    }
}

#[derive(Clone, Copy)]
struct AggregateSample {
    sampled_at_ms: i64,
    cpu_percent: f64,
    rss_bytes: f64,
    process_count: f64,
    io_read_bytes: f64,
    io_write_bytes: f64,
}

struct ProcessSampleRow {
    sampled_at_ms: i64,
    process: TelemetryProcess,
    cpu_time_ms: f64,
    io_read_bytes: f64,
    io_write_bytes: f64,
}

fn aligned_bucket_start(ms: i64, bucket_ms: i64) -> i64 {
    ms.div_euclid(bucket_ms) * bucket_ms
}

fn summarize_processes(samples: Vec<ProcessSampleRow>) -> Vec<ProcessSummary> {
    let mut groups: Vec<Vec<ProcessSampleRow>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for sample in samples {
        let key = process_identity_key(sample.process.pid, sample.process.start_time_ms);
        let slot = *index.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[slot].push(sample);
    }
    let mut summaries: Vec<ProcessSummary> = groups
        .into_iter()
        .map(|mut rows| {
            rows.sort_by_key(|row| row.sampled_at_ms);
            let first = &rows[0];
            let latest = &rows[rows.len() - 1];
            let cpu_total = rows
                .iter()
                .fold(0.0, |total, row| total + row.process.cpu_percent);
            ProcessSummary {
                pid: latest.process.pid,
                start_time_ms: latest.process.start_time_ms,
                ppid: latest.process.ppid,
                depth: latest.process.depth,
                name: latest.process.name.clone(),
                command: latest.process.command.clone(),
                category: latest.process.category,
                first_seen_at: first.process.first_seen_at,
                last_seen_at: latest.process.last_seen_at,
                current_cpu_percent: latest.process.cpu_percent,
                avg_cpu_percent: cpu_total / rows.len() as f64,
                max_cpu_percent: rows.iter().fold(f64::NEG_INFINITY, |max, row| {
                    max.max(row.process.cpu_percent)
                }),
                cpu_time_ms: rows.iter().fold(0.0, |total, row| total + row.cpu_time_ms),
                current_rss_bytes: latest.process.resident_bytes,
                peak_rss_bytes: rows.iter().fold(f64::NEG_INFINITY, |max, row| {
                    max.max(row.process.resident_bytes)
                }),
                io_read_bytes: rows
                    .iter()
                    .fold(0.0, |total, row| total + row.io_read_bytes),
                io_write_bytes: rows
                    .iter()
                    .fold(0.0, |total, row| total + row.io_write_bytes),
                io_semantics: latest.process.io_semantics.clone(),
                sample_count: rows.len(),
            }
        })
        .collect();
    summaries.sort_by(|left, right| {
        (right.cpu_time_ms - left.cpu_time_ms)
            .partial_cmp(&0.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                (right.peak_rss_bytes - left.peak_rss_bytes)
                    .partial_cmp(&0.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    summaries
}

fn build_buckets(
    samples: &[AggregateSample],
    now_ms: i64,
    bucket_ms: i64,
    start_ms: i64,
) -> Vec<Bucket> {
    let mut buckets = Vec::new();
    // Samples arrive sorted by sampledAtMs, so one cursor walks them across all buckets.
    let mut index = 0;
    let mut started_at_ms = start_ms;
    while started_at_ms < now_ms {
        let next_grid_ms = aligned_bucket_start(started_at_ms, bucket_ms) + bucket_ms;
        let ended_at_ms = now_ms.min(next_grid_ms);
        let is_last = ended_at_ms == now_ms;
        while index < samples.len() && samples[index].sampled_at_ms < started_at_ms {
            index += 1;
        }
        let mut count = 0usize;
        let mut cpu_total = 0.0;
        let mut max_cpu = f64::NEG_INFINITY;
        let mut max_rss = f64::NEG_INFINITY;
        let mut max_count = f64::NEG_INFINITY;
        let mut io_read = 0.0;
        let mut io_write = 0.0;
        while let Some(sample) = samples.get(index) {
            let past = if is_last {
                sample.sampled_at_ms > ended_at_ms
            } else {
                sample.sampled_at_ms >= ended_at_ms
            };
            if past {
                break;
            }
            count += 1;
            cpu_total += sample.cpu_percent;
            max_cpu = max_cpu.max(sample.cpu_percent);
            max_rss = max_rss.max(sample.rss_bytes);
            max_count = max_count.max(sample.process_count);
            io_read += sample.io_read_bytes;
            io_write += sample.io_write_bytes;
            index += 1;
        }
        let empty = count == 0;
        buckets.push(Bucket {
            started_at: started_at_ms,
            ended_at: ended_at_ms,
            avg_cpu_percent: if empty { 0.0 } else { cpu_total / count as f64 },
            max_cpu_percent: if empty { 0.0 } else { max_cpu },
            max_rss_bytes: if empty { 0.0 } else { max_rss },
            io_read_bytes: io_read,
            io_write_bytes: io_write,
            max_process_count: if empty { 0.0 } else { max_count },
        });
        started_at_ms = ended_at_ms;
    }
    buckets
}

fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

pub fn build_history(input: HistoryInput<'_>) -> History {
    let read_at_ms = input.read_at_ms;
    let (window_ms, bucket_ms) = normalize_input(input.window_ms, input.bucket_ms);
    let window_start_ms = read_at_ms - window_ms;
    let mut eligible: Vec<MonitorSnapshot> = input
        .snapshots
        .into_iter()
        .filter(|snapshot| snapshot.sampled_at_unix_ms <= read_at_ms)
        .collect();
    eligible.sort_by_key(|snapshot| snapshot.sampled_at_unix_ms);
    let first_in_window = eligible
        .iter()
        .position(|snapshot| snapshot.sampled_at_unix_ms >= window_start_ms)
        .unwrap_or(eligible.len());
    let in_window_count = eligible.len() - first_in_window;
    let skip = first_in_window.saturating_sub(1);
    let has_preceding = first_in_window > 0;
    let snapshots: Vec<MonitorSnapshot> = eligible.into_iter().skip(skip).collect();

    let mut aggregate_samples = Vec::new();
    let mut legacy_samples = Vec::new();
    let mut process_samples = Vec::new();
    let mut previous: HashMap<String, ProcessState> = HashMap::new();
    let mut previous_snapshot_at_ms: Option<i64> = None;
    let earliest = snapshots
        .first()
        .map(|snapshot| snapshot.sampled_at_unix_ms);
    let latest = snapshots.last().map(|snapshot| snapshot.sampled_at_unix_ms);
    // Native history sequences are contiguous unless samples were pruned (e.g. clock rollback).
    let has_continuity = in_window_count > 0
        && snapshots
            .windows(2)
            .all(|pair| pair[1].sequence == pair[0].sequence + 1);
    let has_explicit_external = snapshots
        .iter()
        .all(|snapshot| snapshot.external_processes.is_some());
    let baseline_horizon_ms = earliest.unwrap_or(window_start_ms);
    let uncovered_prefix_end_slot = (!has_preceding)
        .then_some(earliest)
        .flatten()
        .map(|ms| aligned_bucket_start(ms, bucket_ms));
    let latest_slot = latest.map(|ms| aligned_bucket_start(ms, bucket_ms));
    let mut recomputed: HashSet<i64> =
        HashSet::from([aligned_bucket_start(window_start_ms, bucket_ms)]);

    for snapshot in &snapshots {
        let at = snapshot.sampled_at_unix_ms;
        let fraction = match previous_snapshot_at_ms {
            Some(prev) if prev < window_start_ms && at > prev => {
                ((at - window_start_ms) as f64 / (at - prev) as f64).clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        previous_snapshot_at_ms = Some(at);
        let external = snapshot.external_processes.as_deref().unwrap_or_default();
        let in_window = at >= window_start_ms;
        if in_window {
            let slot = aligned_bucket_start(at, bucket_ms);
            if fraction < 1.0
                || snapshot.processes.iter().any(|process| {
                    let state =
                        previous.get(&process_identity_key(process.pid, process.start_time_ms));
                    let electron_root = external.iter().find(|root| root.pid == process.pid);
                    (state.is_none() && (at - baseline_horizon_ms) as f64 <= MAX_DELTA_INTERVAL_MS)
                        || electron_root.is_some_and(|root| {
                            root.start_time_ms.is_none()
                                && state.map(|state| state.process.category)
                                    != Some("electron-main")
                        })
                })
            {
                recomputed.insert(slot);
            }
        }
        let merged = merge_processes(MergeInput {
            server_pid: input.server_pid,
            sidecar_pid: input.sidecar_pid,
            fallback_sampled_at_ms: at,
            native: Some(snapshot),
            previous: &previous,
            counters: Counters::default(),
            update_previous: true,
            accumulate_counters: false,
        });
        // Keep absent identities' baselines without copying every exited process on each sample.
        previous.extend(merged.previous.unwrap_or_default());
        if !in_window {
            continue;
        }
        let deltas: Vec<_> = merged
            .deltas
            .into_iter()
            .map(|mut delta| {
                if fraction != 1.0 {
                    delta.cpu_time_ms = js_round(delta.cpu_time_ms * fraction);
                    delta.io_read_bytes = js_round(delta.io_read_bytes * fraction);
                    delta.io_write_bytes = js_round(delta.io_write_bytes * fraction);
                }
                delta
            })
            .collect();
        let sum = |filter: &dyn Fn(&str) -> bool, field: fn(&super::model::ProcessDelta) -> f64| {
            deltas
                .iter()
                .filter(|delta| filter(delta.category))
                .fold(0.0, |total, delta| total + field(delta))
        };
        let all = |_: &str| true;
        let backend = |category: &str| {
            matches!(
                category,
                "server" | "server-child" | "provider-root" | "terminal-root"
            )
        };
        aggregate_samples.push(AggregateSample {
            sampled_at_ms: at,
            cpu_percent: merged.groups.all_t3.current_cpu_percent,
            rss_bytes: merged.groups.all_t3.current_rss_bytes,
            process_count: merged.groups.all_t3.process_count as f64,
            io_read_bytes: sum(&all, |d| d.io_read_bytes),
            io_write_bytes: sum(&all, |d| d.io_write_bytes),
        });
        legacy_samples.push(AggregateSample {
            sampled_at_ms: at,
            cpu_percent: merged.groups.backend.current_cpu_percent,
            rss_bytes: merged.groups.backend.current_rss_bytes,
            process_count: merged.groups.backend.process_count as f64,
            io_read_bytes: sum(&backend, |d| d.io_read_bytes),
            io_write_bytes: sum(&backend, |d| d.io_write_bytes),
        });
        let by_identity: HashMap<&str, &super::model::ProcessDelta> = deltas
            .iter()
            .map(|delta| (delta.identity_key.as_str(), delta))
            .collect();
        for process in merged.processes {
            let delta = by_identity
                .get(process_identity_key(process.pid, process.start_time_ms).as_str())
                .copied();
            process_samples.push(ProcessSampleRow {
                sampled_at_ms: at,
                cpu_time_ms: delta.map_or(0.0, |d| d.cpu_time_ms),
                io_read_bytes: delta.map_or(0.0, |d| d.io_read_bytes),
                io_write_bytes: delta.map_or(0.0, |d| d.io_write_bytes),
                process,
            });
        }
    }

    let incremental_requested = input
        .since_timestamp
        .is_some_and(|since| since >= window_start_ms && since <= read_at_ms);
    let tail_start_ms = match input.since_timestamp {
        Some(since) if incremental_requested => {
            window_start_ms.max(aligned_bucket_start(since, bucket_ms))
        }
        _ => window_start_ms,
    };
    let full = build_buckets(&aggregate_samples, read_at_ms, bucket_ms, window_start_ms);
    let full_legacy = build_buckets(&legacy_samples, read_at_ms, bucket_ms, window_start_ms);
    let slice = |buckets: &[Bucket]| -> Vec<Bucket> {
        buckets
            .iter()
            .filter(|bucket| {
                let slot = aligned_bucket_start(bucket.started_at, bucket_ms);
                uncovered_prefix_end_slot.is_some_and(|end| slot <= end)
                    || latest_slot.is_some_and(|latest| slot >= latest)
                    || recomputed.contains(&slot)
                    || bucket.started_at >= tail_start_ms
            })
            .cloned()
            .collect()
    };
    let can_slice = incremental_requested && has_continuity && has_explicit_external;
    let sliced = if can_slice {
        slice(&full)
    } else {
        full.clone()
    };
    let incremental = can_slice && sliced.len() < full.len();
    let legacy = if incremental {
        slice(&full_legacy)
    } else {
        full_legacy
    };

    History {
        read_at_ms,
        window_ms,
        bucket_ms,
        sample_interval_ms: input.sample_interval_ms,
        retained_sample_count: aggregate_samples.len() + process_samples.len(),
        buckets: if incremental { sliced } else { full },
        legacy_backend_buckets: legacy,
        top_processes: summarize_processes(process_samples),
        health: input.health.clone(),
        incremental,
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::{MonitorSnapshot, ProcessSample};
    use super::*;

    fn sample(pid: i64, ppid: i64, cpu_time_ms: f64, rss: f64) -> ProcessSample {
        ProcessSample {
            pid,
            ppid,
            start_time_ms: 1,
            run_time_ms: 0.0,
            name: "node".into(),
            command: "node".into(),
            status: "Running".into(),
            cpu_percent: 0.0,
            cpu_time_ms,
            resident_bytes: rss,
            virtual_bytes: 0.0,
            io_read_bytes: 0.0,
            io_write_bytes: 0.0,
            io_semantics: "storage".into(),
        }
    }

    fn snapshot(sequence: u64, at: i64, processes: Vec<ProcessSample>) -> MonitorSnapshot {
        MonitorSnapshot {
            sequence,
            sampled_at_unix_ms: at,
            collection_duration_micros: 0,
            scanned_process_count: 0,
            retained_process_count: 0,
            inaccessible_process_count: 0,
            request_id: None,
            external_processes: Some(Vec::new()),
            processes,
        }
    }

    fn input(
        snapshots: Vec<MonitorSnapshot>,
        since: Option<i64>,
        health: &Value,
    ) -> HistoryInput<'_> {
        HistoryInput {
            read_at_ms: 100_500,
            window_ms: 10_000,
            bucket_ms: 2_000,
            since_timestamp: since,
            sample_interval_ms: 1_000,
            server_pid: 10,
            sidecar_pid: None,
            snapshots,
            health,
        }
    }

    #[test]
    fn normalizes_window_and_bucket() {
        assert_eq!(normalize_input(0, 0), (1_000, 1_000));
        assert_eq!(normalize_input(10 * 3_600_000, 5_000), (3_600_000, 5_000));
        assert_eq!(normalize_input(60_000, 120_000), (60_000, 60_000));
    }

    #[test]
    fn buckets_align_to_the_grid_and_close_at_read_time() {
        let health = json!({});
        let history = build_history(input(Vec::new(), None, &health));
        let edges: Vec<(i64, i64)> = history
            .buckets
            .iter()
            .map(|bucket| (bucket.started_at, bucket.ended_at))
            .collect();
        assert_eq!(
            edges,
            vec![
                (90_500, 92_000),
                (92_000, 94_000),
                (94_000, 96_000),
                (96_000, 98_000),
                (98_000, 100_000),
                (100_000, 100_500),
            ]
        );
        assert!(!history.incremental);
        assert_eq!(history.retained_sample_count, 0);
    }

    #[test]
    fn aggregates_samples_and_summarizes_processes() {
        let health = json!({});
        let snapshots = vec![
            snapshot(1, 91_000, vec![sample(10, 1, 0.0, 100.0)]),
            snapshot(2, 92_000, vec![sample(10, 1, 500.0, 300.0)]),
            snapshot(3, 100_500, vec![sample(10, 1, 600.0, 200.0)]),
        ];
        let history = build_history(input(snapshots, None, &health));
        assert_eq!(history.buckets[0].max_rss_bytes, 100.0);
        assert_eq!(history.buckets[1].avg_cpu_percent, 50.0);
        assert_eq!(history.buckets[5].max_process_count, 1.0);
        let top = &history.top_processes[0];
        assert_eq!(top.sample_count, 3);
        assert_eq!(top.cpu_time_ms, 600.0);
        assert_eq!(top.peak_rss_bytes, 300.0);
        assert_eq!(top.current_rss_bytes, 200.0);
        assert_eq!(history.retained_sample_count, 6);
    }

    #[test]
    fn slices_an_incremental_tail_only_with_continuous_sequences() {
        let health = json!({});
        let snapshots = (0..10)
            .map(|i| {
                snapshot(
                    i + 1,
                    80_000 + i as i64 * 1_000,
                    vec![sample(10, 1, 0.0, 1.0)],
                )
            })
            .chain(std::iter::once(snapshot(
                11,
                100_000,
                vec![sample(10, 1, 0.0, 1.0)],
            )))
            .collect::<Vec<_>>();
        let history = build_history(input(snapshots.clone(), Some(98_500), &health));
        assert!(history.incremental);
        let starts: Vec<i64> = history.buckets.iter().map(|b| b.started_at).collect();
        assert_eq!(starts, vec![90_500, 98_000, 100_000]);
        let mut gapped = snapshots;
        gapped[10].sequence = 99;
        assert!(!build_history(input(gapped, Some(98_500), &health)).incremental);
    }
}
