//! Resource telemetry snapshots plus the process diagnostics built on them, as in
//! `apps/server/src/resourceTelemetry/ResourceTelemetry.ts` and
//! `apps/server/src/diagnostics/{ProcessDiagnostics,ProcessResourceMonitor}.ts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::history::{HistoryInput, build_history, normalize_input};
use super::model::{
    Counters, Groups, MergeInput, MonitorSnapshot, ProcessState, TelemetryProcess, merge_processes,
};
use super::native::{NativeClient, NativeHealth, NativeSnapshot};
use super::{iso, js_trim, none, num, opt, some};

#[derive(Clone)]
pub struct Snapshot {
    pub read_at: i64,
    pub sample_interval_ms: u64,
    pub processes: Vec<TelemetryProcess>,
    pub groups: Groups,
    pub attribution_read_at: i64,
    pub health: Value,
}

impl Snapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "readAt": iso(self.read_at),
            "sampleIntervalMs": self.sample_interval_ms,
            "processes": self.processes.iter().map(TelemetryProcess::to_json).collect::<Vec<_>>(),
            "groups": self.groups.to_json(),
            "power": {
                "source": "unknown",
                "idle": "unknown",
                "idleSeconds": null,
                "locked": "unknown",
                "suspended": false,
                "onBattery": "unknown",
                "lowPowerMode": "unknown",
                "thermalState": "unknown",
                "stale": true,
                "updatedAt": iso(self.read_at),
            },
            "speedLimitPercent": none(),
            // Nothing in this server records attribution (Node's provider event NDJSON logger does).
            "attribution": {"readAt": iso(self.attribution_read_at), "entries": []},
            "health": self.health,
        })
    }
}

struct State {
    native_snapshot: Option<Arc<MonitorSnapshot>>,
    previous: HashMap<String, ProcessState>,
    counters: Counters,
    latest: Snapshot,
    last_native_sequence: u64,
    last_native_generation: u64,
}

struct Live {
    retain: usize,
    task: Option<tokio::task::JoinHandle<()>>,
}

pub struct Telemetry {
    native: Arc<NativeClient>,
    server_pid: i64,
    desktop_error: String,
    state: tokio::sync::Mutex<State>,
    live: tokio::sync::Mutex<Live>,
    live_count: AtomicUsize,
    changes: broadcast::Sender<Arc<Value>>,
}

fn build_health(
    native: &NativeHealth,
    desktop_error: &str,
    snapshot: Option<&MonitorSnapshot>,
) -> Value {
    let count = |field: fn(&MonitorSnapshot) -> u64| snapshot.map_or(0, field);
    json!({
        "native": {
            "status": native.status,
            "lastSampleAt": opt(native.last_sample_at.map(iso)),
            "lastError": opt(native.last_error.as_deref().map(js_trim)),
        },
        "desktop": {
            "status": "unavailable",
            "lastSampleAt": none(),
            "lastError": some(desktop_error),
        },
        "sidecarVersion": opt(native.hello.as_ref().map(|hello| js_trim(&hello.sidecar_version))),
        "sidecarPid": opt(native.hello.as_ref().map(|hello| hello.sidecar_pid)),
        "restartCount": native.restart_count,
        "collectionDurationMicros": count(|s| s.collection_duration_micros),
        "scannedProcessCount": count(|s| s.scanned_process_count),
        "retainedProcessCount": count(|s| s.retained_process_count),
        "inaccessibleProcessCount": count(|s| s.inaccessible_process_count),
    })
}

fn format_elapsed(run_time_ms: f64) -> String {
    let total_seconds = (run_time_ms / 1_000.0).floor().max(0.0) as u64;
    let (hours, minutes, seconds) = (
        total_seconds / 3_600,
        (total_seconds % 3_600) / 60,
        total_seconds % 60,
    );
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// `command || name || "unknown"`.
fn display_command<'a>(command: &'a str, name: &'a str) -> &'a str {
    [command, name]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or("unknown")
}

fn can_signal_category(category: &str) -> bool {
    matches!(category, "server-child" | "provider-root" | "terminal-root")
}

fn is_legacy_backend_category(category: &str) -> bool {
    category == "server" || can_signal_category(category)
}

impl Telemetry {
    pub fn start(cwd: std::path::PathBuf, desktop_mode: bool) -> Arc<Self> {
        let native = NativeClient::start(cwd);
        let now = crate::time::now_ms();
        let health = native.health();
        let desktop_error = format!(
            "Desktop telemetry descriptor is unavailable in '{}' mode.",
            if desktop_mode { "desktop" } else { "web" }
        );
        let latest = Snapshot {
            read_at: now,
            sample_interval_ms: health.sample_interval_ms,
            processes: Vec::new(),
            groups: Groups::default(),
            attribution_read_at: now,
            health: build_health(&health, &desktop_error, None),
        };
        let telemetry = Arc::new(Self {
            server_pid: i64::from(std::process::id()),
            desktop_error,
            state: tokio::sync::Mutex::new(State {
                native_snapshot: None,
                previous: HashMap::new(),
                counters: Counters::default(),
                latest,
                last_native_sequence: 0,
                last_native_generation: health.restart_count,
            }),
            live: tokio::sync::Mutex::new(Live {
                retain: 0,
                task: None,
            }),
            live_count: AtomicUsize::new(0),
            changes: broadcast::channel(8).0,
            native,
        });
        let me = telemetry.clone();
        let mut health_changes = me.native.health_changes.subscribe();
        tokio::spawn(async move {
            // The supervisor may have published before this subscription existed.
            me.refresh_health().await;
            loop {
                match health_changes.recv().await {
                    Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        me.refresh_health().await;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        telemetry
    }

    fn publish(&self, snapshot: &Snapshot) {
        if self.changes.receiver_count() > 0 {
            let _ = self.changes.send(Arc::new(snapshot.to_json()));
        }
    }

    async fn refresh_health(&self) {
        let mut state = self.state.lock().await;
        let health = self.native.health();
        state.latest.health = build_health(
            &health,
            &self.desktop_error,
            state.native_snapshot.as_deref(),
        );
        if self.live_count.load(Ordering::SeqCst) > 0 {
            self.publish(&state.latest);
        }
    }

    async fn ingest(&self, incoming: NativeSnapshot) -> Snapshot {
        let mut state = self.state.lock().await;
        let health = self.native.health();
        let generation = incoming.generation;
        let sequence = incoming.snapshot.sequence;
        if generation < health.restart_count
            || generation < state.last_native_generation
            || (generation == state.last_native_generation
                && sequence <= state.last_native_sequence)
        {
            return state.latest.clone();
        }
        let merged = merge_processes(MergeInput {
            server_pid: self.server_pid,
            sidecar_pid: health.hello.as_ref().map(|hello| hello.sidecar_pid),
            fallback_sampled_at_ms: state.latest.read_at,
            native: Some(&incoming.snapshot),
            previous: &state.previous,
            counters: state.counters,
            update_previous: true,
            accumulate_counters: true,
        });
        let snapshot = Snapshot {
            read_at: merged.sampled_at_ms,
            sample_interval_ms: health.sample_interval_ms,
            processes: merged.processes,
            groups: merged.groups,
            attribution_read_at: crate::time::now_ms(),
            health: build_health(&health, &self.desktop_error, Some(&incoming.snapshot)),
        };
        if let Some(previous) = merged.previous {
            state.previous = previous;
        }
        state.counters = merged.counters;
        state.native_snapshot = Some(incoming.snapshot);
        state.latest = snapshot.clone();
        state.last_native_sequence = sequence;
        state.last_native_generation = generation;
        self.publish(&snapshot);
        snapshot
    }

    pub async fn latest(&self) -> Snapshot {
        self.state.lock().await.latest.clone()
    }

    pub async fn refresh(&self) -> Result<Snapshot, String> {
        let sample = self.native.sample_now().await?;
        Ok(self.ingest(sample).await)
    }

    /// The latest snapshot and a receiver for later ones; call `release` when done.
    pub async fn subscribe(self: &Arc<Self>) -> (Snapshot, broadcast::Receiver<Arc<Value>>) {
        let state = self.state.lock().await;
        self.acquire_live().await;
        let latest = state.latest.clone();
        (latest, self.changes.subscribe())
    }

    async fn acquire_live(self: &Arc<Self>) {
        let mut live = self.live.lock().await;
        if live.retain > 0 {
            live.retain += 1;
            self.live_count.store(live.retain, Ordering::SeqCst);
            return;
        }
        let mut snapshots = self.native.snapshots.subscribe();
        self.native.change_live(1).await;
        let me = self.clone();
        live.task = Some(tokio::spawn(async move {
            let sample = async {
                if let Ok(sample) = me.native.sample_now().await {
                    me.ingest(sample).await;
                }
                std::future::pending::<()>().await;
            };
            let stream = async {
                loop {
                    match snapshots.recv().await {
                        Ok(snapshot) => {
                            me.ingest(snapshot).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return,
                    }
                }
            };
            tokio::select! {
                () = sample => {}
                () = stream => {}
            }
        }));
        live.retain = 1;
        self.live_count.store(1, Ordering::SeqCst);
    }

    pub async fn release(&self) {
        let mut live = self.live.lock().await;
        if live.retain <= 1 {
            live.retain = 0;
            self.live_count.store(0, Ordering::SeqCst);
            if let Some(task) = live.task.take() {
                task.abort();
                self.native.change_live(-1).await;
            }
            return;
        }
        live.retain -= 1;
        self.live_count.store(live.retain, Ordering::SeqCst);
    }

    pub async fn read_history(
        &self,
        window_ms: i64,
        bucket_ms: i64,
        since: Option<i64>,
    ) -> super::history::History {
        let read_at_ms = crate::time::now_ms();
        let (window_ms, bucket_ms) = normalize_input(window_ms, bucket_ms);
        let snapshots = self
            .native
            .read_history(window_ms)
            .await
            .unwrap_or_default();
        let native = self.native.health();
        let health = {
            let state = self.state.lock().await;
            build_health(
                &native,
                &self.desktop_error,
                state.native_snapshot.as_deref(),
            )
        };
        build_history(HistoryInput {
            read_at_ms,
            window_ms,
            bucket_ms,
            since_timestamp: since,
            sample_interval_ms: native.sample_interval_ms,
            server_pid: self.server_pid,
            sidecar_pid: native.hello.as_ref().map(|hello| hello.sidecar_pid),
            snapshots,
            health: &health,
        })
    }

    pub async fn retry(&self) -> Value {
        let accepted = self.native.retry();
        json!({"accepted": accepted, "snapshot": self.latest().await.to_json()})
    }

    pub async fn process_diagnostics(&self) -> Value {
        let snapshot = match self.refresh().await {
            Ok(snapshot) => snapshot,
            Err(_) => self.latest().await,
        };
        let processes: Vec<&TelemetryProcess> = snapshot
            .processes
            .iter()
            .filter(|entry| can_signal_category(entry.category))
            .collect();
        let entries: Vec<Value> = processes
            .iter()
            .map(|entry| {
                json!({
                    "pid": entry.pid,
                    "startTimeMs": entry.start_time_ms,
                    "ppid": entry.ppid,
                    "pgid": none(),
                    "status": js_trim(if entry.status.is_empty() { "Unknown" } else { &entry.status }),
                    "cpuPercent": num(entry.cpu_percent),
                    "rssBytes": num(entry.resident_bytes),
                    "elapsed": format_elapsed(entry.run_time_ms),
                    "command": js_trim(display_command(&entry.command, &entry.name)),
                    "depth": (entry.depth - 1).max(0),
                    "childPids": entry.child_pids,
                })
            })
            .collect();
        let last_error = snapshot.health["native"]["lastError"]["value"].as_str();
        json!({
            "serverPid": self.server_pid,
            "readAt": iso(snapshot.read_at),
            "processCount": processes.len(),
            "totalRssBytes": num(processes.iter().fold(0.0, |total, e| total + e.resident_bytes)),
            "totalCpuPercent": num(processes.iter().fold(0.0, |total, e| total + e.cpu_percent)),
            "processes": entries,
            "error": opt(last_error.map(|message| json!({"message": message}))),
        })
    }

    pub async fn signal(&self, pid: i64, start_time_ms: i64, signal: &str) -> Value {
        let result = |signaled: bool, message: Option<String>| json!({"pid": pid, "signal": signal, "signaled": signaled, "message": opt(message)});
        if pid == self.server_pid {
            return result(
                false,
                Some("Refusing to signal the T3 server process.".into()),
            );
        }
        let Ok(current) = self.refresh().await else {
            return result(
                false,
                Some(format!(
                    "Could not refresh process {pid}; refusing to signal a stale identity."
                )),
            );
        };
        let Some(selected) = current
            .processes
            .iter()
            .find(|entry| entry.pid == pid && entry.start_time_ms == start_time_ms)
        else {
            return result(
                false,
                Some(format!(
                    "Process {pid} no longer matches the selected process identity."
                )),
            );
        };
        if !can_signal_category(selected.category) {
            return result(
                false,
                Some(format!(
                    "Process {pid} is not a signalable T3 backend descendant."
                )),
            );
        }
        if send_signal(pid, signal) {
            result(true, None)
        } else {
            result(
                false,
                Some(format!("Failed to signal process {pid} with {signal}.")),
            )
        }
    }

    pub async fn legacy_history(
        &self,
        window_ms: i64,
        bucket_ms: i64,
        since: Option<i64>,
    ) -> Value {
        let history = self.read_history(window_ms, bucket_ms, since).await;
        let top: Vec<Value> = history
            .top_processes
            .iter()
            .filter(|entry| is_legacy_backend_category(entry.category))
            .map(|entry| {
                json!({
                    "processKey": format!("{}:{}", entry.pid, entry.start_time_ms),
                    "pid": entry.pid,
                    "ppid": entry.ppid,
                    "command": js_trim(display_command(&entry.command, &entry.name)),
                    "depth": entry.depth,
                    "isServerRoot": entry.category == "server",
                    "firstSeenAt": iso(entry.first_seen_at),
                    "lastSeenAt": iso(entry.last_seen_at),
                    "currentCpuPercent": num(entry.current_cpu_percent),
                    "avgCpuPercent": num(entry.avg_cpu_percent),
                    "maxCpuPercent": num(entry.max_cpu_percent),
                    "cpuSecondsApprox": num(entry.cpu_time_ms / 1_000.0),
                    "currentRssBytes": num(entry.current_rss_bytes),
                    "maxRssBytes": num(entry.peak_rss_bytes),
                    "sampleCount": entry.sample_count,
                })
            })
            .collect();
        let total_cpu = top.iter().fold(0.0, |total, entry| {
            total + entry["cpuSecondsApprox"].as_f64().unwrap_or(0.0)
        });
        let last_error = history.health["native"]["lastError"]["value"].as_str();
        let mut out = json!({
            "readAt": iso(history.read_at_ms),
            "windowMs": history.window_ms,
            "bucketMs": history.bucket_ms,
            "sampleIntervalMs": history.sample_interval_ms,
            "retainedSampleCount": history.retained_sample_count,
            "totalCpuSecondsApprox": num(total_cpu),
            "buckets": history.legacy_backend_buckets.iter().map(super::history::Bucket::to_legacy_json).collect::<Vec<_>>(),
            "topProcesses": top,
            "error": opt(last_error.map(|message| json!({
                "failureTag": "ProcessDiagnosticsQueryFailedError",
                "message": message,
            }))),
        });
        if history.incremental {
            out["incremental"] = json!(true);
        }
        out
    }
}

#[cfg(unix)]
fn send_signal(pid: i64, signal: &str) -> bool {
    use rustix::process::{Pid, Signal, kill_process};
    let signal = if signal == "SIGKILL" {
        Signal::KILL
    } else {
        Signal::INT
    };
    i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .is_some_and(|pid| kill_process(pid, signal).is_ok())
}

#[cfg(not(unix))]
fn send_signal(_pid: i64, _signal: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_elapsed_like_ps() {
        assert_eq!(format_elapsed(0.0), "0:00");
        assert_eq!(format_elapsed(-5_000.0), "0:00");
        assert_eq!(format_elapsed(65_999.0), "1:05");
        assert_eq!(format_elapsed(3_600_000.0), "1:00:00");
        assert_eq!(format_elapsed(36_610_000.0), "10:10:10");
    }

    #[test]
    fn only_backend_descendants_are_signalable() {
        assert!(can_signal_category("server-child"));
        assert!(can_signal_category("provider-root"));
        assert!(can_signal_category("terminal-root"));
        assert!(!can_signal_category("server"));
        assert!(!can_signal_category("resource-monitor"));
        assert!(!can_signal_category("electron-main"));
        assert!(is_legacy_backend_category("server"));
        assert!(!is_legacy_backend_category("resource-monitor"));
    }
}
