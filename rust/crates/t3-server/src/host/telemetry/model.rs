//! Process merging and group aggregation, as in `apps/server/src/resourceTelemetry/Model.ts`.
//! This server never runs under the desktop app, so no Electron metrics or roots are merged.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{iso, num};

pub const MAX_DELTA_INTERVAL_MS: f64 = 30_000.0;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessSample {
    pub pid: i64,
    pub ppid: i64,
    pub start_time_ms: i64,
    pub run_time_ms: f64,
    pub name: String,
    pub command: String,
    pub status: String,
    pub cpu_percent: f64,
    pub cpu_time_ms: f64,
    pub resident_bytes: f64,
    pub virtual_bytes: f64,
    pub io_read_bytes: f64,
    pub io_write_bytes: f64,
    pub io_semantics: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalProcess {
    pub pid: i64,
    pub start_time_ms: Option<i64>,
}

/// A `snapshot` event from the resource monitor sidecar.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorSnapshot {
    pub sequence: u64,
    pub sampled_at_unix_ms: i64,
    pub collection_duration_micros: u64,
    pub scanned_process_count: u64,
    pub retained_process_count: u64,
    pub inaccessible_process_count: u64,
    pub request_id: Option<String>,
    pub external_processes: Option<Vec<ExternalProcess>>,
    pub processes: Vec<ProcessSample>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TelemetryProcess {
    pub pid: i64,
    pub start_time_ms: i64,
    pub ppid: i64,
    pub child_pids: Vec<i64>,
    pub depth: i64,
    pub name: String,
    pub command: String,
    pub status: String,
    pub category: &'static str,
    pub cpu_percent: f64,
    pub cpu_time_ms: f64,
    pub resident_bytes: f64,
    pub peak_resident_bytes: f64,
    pub virtual_bytes: f64,
    pub io_read_bytes: f64,
    pub io_write_bytes: f64,
    pub io_read_bytes_per_second: f64,
    pub io_write_bytes_per_second: f64,
    pub io_semantics: String,
    pub run_time_ms: f64,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

impl TelemetryProcess {
    pub fn to_json(&self) -> Value {
        json!({
            "identity": {"pid": self.pid, "startTimeMs": self.start_time_ms},
            "ppid": self.ppid,
            "childPids": self.child_pids,
            "depth": self.depth,
            "name": self.name,
            "command": self.command,
            "status": self.status,
            "category": self.category,
            "cpuPercent": num(self.cpu_percent),
            "cpuTimeMs": num(self.cpu_time_ms),
            "residentBytes": num(self.resident_bytes),
            "peakResidentBytes": num(self.peak_resident_bytes),
            "virtualBytes": num(self.virtual_bytes),
            "ioReadBytes": num(self.io_read_bytes),
            "ioWriteBytes": num(self.io_write_bytes),
            "ioReadBytesPerSecond": num(self.io_read_bytes_per_second),
            "ioWriteBytesPerSecond": num(self.io_write_bytes_per_second),
            "ioSemantics": self.io_semantics,
            "runTimeMs": num(self.run_time_ms),
            "firstSeenAt": iso(self.first_seen_at),
            "lastSeenAt": iso(self.last_seen_at),
        })
    }
}

#[derive(Clone, Debug)]
pub struct ProcessState {
    pub process: TelemetryProcess,
    pub sampled_at_ms: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroupCounters {
    pub cpu_time_ms: f64,
    pub io_read_bytes: f64,
    pub io_write_bytes: f64,
    pub process_starts: f64,
    pub process_exits: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Counters {
    pub backend: GroupCounters,
    pub electron: GroupCounters,
    pub monitor: GroupCounters,
    pub all_t3: GroupCounters,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Aggregate {
    pub process_count: usize,
    pub current_cpu_percent: f64,
    pub cpu_time_ms: f64,
    pub current_rss_bytes: f64,
    pub peak_rss_bytes: f64,
    pub io_read_bytes: f64,
    pub io_write_bytes: f64,
    pub io_read_bytes_per_second: f64,
    pub io_write_bytes_per_second: f64,
    pub process_starts: f64,
    pub process_exits: f64,
}

impl Aggregate {
    fn to_json(&self) -> Value {
        json!({
            "processCount": self.process_count,
            "currentCpuPercent": num(self.current_cpu_percent),
            "cpuTimeMs": num(self.cpu_time_ms),
            "currentRssBytes": num(self.current_rss_bytes),
            "peakRssBytes": num(self.peak_rss_bytes),
            "ioReadBytes": num(self.io_read_bytes),
            "ioWriteBytes": num(self.io_write_bytes),
            "ioReadBytesPerSecond": num(self.io_read_bytes_per_second),
            "ioWriteBytesPerSecond": num(self.io_write_bytes_per_second),
            "processStarts": num(self.process_starts),
            "processExits": num(self.process_exits),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Groups {
    pub backend: Aggregate,
    pub electron: Aggregate,
    pub monitor: Aggregate,
    pub all_t3: Aggregate,
}

impl Groups {
    pub fn to_json(&self) -> Value {
        json!({
            "backend": self.backend.to_json(),
            "electron": self.electron.to_json(),
            "monitor": self.monitor.to_json(),
            "allT3": self.all_t3.to_json(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct ProcessDelta {
    pub identity_key: String,
    pub category: &'static str,
    pub cpu_time_ms: f64,
    pub io_read_bytes: f64,
    pub io_write_bytes: f64,
}

pub struct MergeInput<'a> {
    pub server_pid: i64,
    pub sidecar_pid: Option<i64>,
    pub fallback_sampled_at_ms: i64,
    pub native: Option<&'a MonitorSnapshot>,
    pub previous: &'a HashMap<String, ProcessState>,
    pub counters: Counters,
    pub update_previous: bool,
    pub accumulate_counters: bool,
}

pub struct MergeResult {
    pub sampled_at_ms: i64,
    pub processes: Vec<TelemetryProcess>,
    /// The next baselines; `None` when `update_previous` was false (keep the old ones).
    pub previous: Option<HashMap<String, ProcessState>>,
    pub counters: Counters,
    pub groups: Groups,
    pub deltas: Vec<ProcessDelta>,
}

pub fn process_identity_key(pid: i64, start_time_ms: i64) -> String {
    format!("{pid}:{start_time_ms}")
}

fn is_script_runtime(lower_name: &str) -> bool {
    let base = lower_name.strip_suffix(".exe").unwrap_or(lower_name);
    matches!(base, "node" | "bun" | "deno")
}

pub fn provider_process_group(name: &str, command: &str) -> Option<&'static str> {
    let lower_name = name.to_lowercase();
    // A script provider has a runtime name. For other processes the name alone determines the group.
    let label = if is_script_runtime(&lower_name) {
        command.to_lowercase()
    } else {
        lower_name
    };
    [
        (&["codex"][..], "codex"),
        (&["claude"][..], "claude"),
        (&["cursor"][..], "cursor"),
        (&["opencode"][..], "opencode"),
        (&["grok"][..], "grok"),
        (&["antigravity", "gemini"][..], "antigravity"),
    ]
    .into_iter()
    .find(|(needles, _)| needles.iter().any(|needle| label.contains(needle)))
    .map(|(_, group)| group)
}

fn finite_non_negative(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Group {
    Backend,
    Electron,
    Monitor,
}

fn category_group(category: &str) -> Group {
    if category == "resource-monitor" {
        Group::Monitor
    } else if category.starts_with("electron-") {
        Group::Electron
    } else {
        Group::Backend
    }
}

fn delta(current: f64, previous: f64, elapsed_ms: f64) -> f64 {
    if elapsed_ms <= 0.0 || elapsed_ms > MAX_DELTA_INTERVAL_MS || current < previous {
        0.0
    } else {
        current - previous
    }
}

fn add(counters: &mut GroupCounters, update: &GroupCounters) {
    counters.cpu_time_ms += update.cpu_time_ms;
    counters.io_read_bytes += update.io_read_bytes;
    counters.io_write_bytes += update.io_write_bytes;
    counters.process_starts += update.process_starts;
    counters.process_exits += update.process_exits;
}

fn bump(counters: &mut Counters, category: &str, update: &GroupCounters) {
    match category_group(category) {
        Group::Backend => add(&mut counters.backend, update),
        Group::Electron => add(&mut counters.electron, update),
        Group::Monitor => add(&mut counters.monitor, update),
    }
    add(&mut counters.all_t3, update);
}

fn apply_lifecycle_counters(
    counters: Counters,
    deltas: &[ProcessDelta],
    current: &[(String, &TelemetryProcess)],
    previous: &HashMap<String, ProcessState>,
) -> Counters {
    let mut next = counters;
    for d in deltas {
        let update = GroupCounters {
            cpu_time_ms: d.cpu_time_ms,
            io_read_bytes: d.io_read_bytes,
            io_write_bytes: d.io_write_bytes,
            ..GroupCounters::default()
        };
        bump(&mut next, d.category, &update);
    }
    let start = GroupCounters {
        process_starts: 1.0,
        ..GroupCounters::default()
    };
    for (key, process) in current {
        if !previous.contains_key(key) {
            bump(&mut next, process.category, &start);
        }
    }
    let exit = GroupCounters {
        process_exits: 1.0,
        ..GroupCounters::default()
    };
    let current_keys: std::collections::HashSet<&str> =
        current.iter().map(|(key, _)| key.as_str()).collect();
    for (key, state) in previous {
        if !current_keys.contains(key.as_str()) {
            bump(&mut next, state.process.category, &exit);
        }
    }
    next
}

fn aggregate<'a>(
    processes: impl Iterator<Item = &'a TelemetryProcess>,
    counters: &GroupCounters,
) -> Aggregate {
    let mut out = Aggregate {
        cpu_time_ms: counters.cpu_time_ms,
        io_read_bytes: counters.io_read_bytes,
        io_write_bytes: counters.io_write_bytes,
        process_starts: counters.process_starts,
        process_exits: counters.process_exits,
        ..Aggregate::default()
    };
    for process in processes {
        out.process_count += 1;
        out.current_cpu_percent += process.cpu_percent;
        out.current_rss_bytes += process.resident_bytes;
        out.peak_rss_bytes += process.peak_resident_bytes;
        out.io_read_bytes_per_second += process.io_read_bytes_per_second;
        out.io_write_bytes_per_second += process.io_write_bytes_per_second;
    }
    out
}

pub fn groups_of(processes: &[TelemetryProcess], counters: &Counters) -> Groups {
    let of = |group: Group| {
        processes
            .iter()
            .filter(move |process| category_group(process.category) == group)
    };
    Groups {
        backend: aggregate(of(Group::Backend), &counters.backend),
        electron: aggregate(of(Group::Electron), &counters.electron),
        monitor: aggregate(of(Group::Monitor), &counters.monitor),
        all_t3: aggregate(processes.iter(), &counters.all_t3),
    }
}

fn children_by_parent(processes: &[&ProcessSample]) -> HashMap<i64, Vec<i64>> {
    let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
    for process in processes {
        children.entry(process.ppid).or_default().push(process.pid);
    }
    children
}

fn process_depths(processes: &[&ProcessSample], roots: &[i64]) -> HashMap<i64, i64> {
    let children = children_by_parent(processes);
    let mut depths = HashMap::new();
    let mut queue: std::collections::VecDeque<(i64, i64)> =
        roots.iter().map(|pid| (*pid, 0)).collect();
    while let Some((pid, depth)) = queue.pop_front() {
        if depths.contains_key(&pid) {
            continue;
        }
        depths.insert(pid, depth);
        for child in children.get(&pid).into_iter().flatten() {
            queue.push_back((*child, depth + 1));
        }
    }
    depths
}

fn order_process_tree(
    processes: Vec<TelemetryProcess>,
    root_pids: &[i64],
) -> Vec<TelemetryProcess> {
    let by_pid: HashMap<i64, usize> = processes
        .iter()
        .enumerate()
        .map(|(index, process)| (process.pid, index))
        .collect();
    let mut children: HashMap<i64, Vec<usize>> = HashMap::new();
    for (index, process) in processes.iter().enumerate() {
        children.entry(process.ppid).or_default().push(index);
    }
    for list in children.values_mut() {
        list.sort_by_key(|index| processes[*index].pid);
    }
    let mut order = Vec::with_capacity(processes.len());
    let mut visited = std::collections::HashSet::new();
    fn visit(
        index: usize,
        processes: &[TelemetryProcess],
        children: &HashMap<i64, Vec<usize>>,
        visited: &mut std::collections::HashSet<i64>,
        order: &mut Vec<usize>,
    ) {
        if !visited.insert(processes[index].pid) {
            return;
        }
        order.push(index);
        for child in children.get(&processes[index].pid).into_iter().flatten() {
            visit(*child, processes, children, visited, order);
        }
    }
    for root in root_pids {
        if let Some(index) = by_pid.get(root) {
            visit(*index, &processes, &children, &mut visited, &mut order);
        }
    }
    let mut rest: Vec<usize> = (0..processes.len()).collect();
    rest.sort_by_key(|index| (processes[*index].depth, processes[*index].pid));
    for index in rest {
        visit(index, &processes, &children, &mut visited, &mut order);
    }
    let mut slots: Vec<Option<TelemetryProcess>> = processes.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| slots[index].take())
        .collect()
}

pub fn merge_processes(input: MergeInput<'_>) -> MergeResult {
    let sampled_at_ms = input.native.map_or(input.fallback_sampled_at_ms, |native| {
        native.sampled_at_unix_ms
    });
    // `new Map(processes.map(...))`: first position, last value per pid.
    let mut processes: Vec<&ProcessSample> = Vec::new();
    let mut positions: HashMap<i64, usize> = HashMap::new();
    for process in input
        .native
        .map(|native| native.processes.iter())
        .into_iter()
        .flatten()
    {
        match positions.get(&process.pid) {
            Some(index) => processes[*index] = process,
            None => {
                positions.insert(process.pid, processes.len());
                processes.push(process);
            }
        }
    }
    let root_pids = [input.server_pid];
    let depths = process_depths(&processes, &root_pids);
    let children = children_by_parent(&processes);

    let mut next_previous = Vec::with_capacity(processes.len());
    let mut deltas = Vec::with_capacity(processes.len());
    let mut normalized = Vec::with_capacity(processes.len());
    for process in &processes {
        let identity_key = process_identity_key(process.pid, process.start_time_ms);
        let previous = input.previous.get(&identity_key);
        let elapsed_ms = previous.map_or(0.0, |previous| {
            (sampled_at_ms - previous.sampled_at_ms) as f64
        });
        let (cpu_delta, read_delta, write_delta) = previous.map_or((0.0, 0.0, 0.0), |previous| {
            (
                delta(
                    process.cpu_time_ms,
                    previous.process.cpu_time_ms,
                    elapsed_ms,
                ),
                delta(
                    process.io_read_bytes,
                    previous.process.io_read_bytes,
                    elapsed_ms,
                ),
                delta(
                    process.io_write_bytes,
                    previous.process.io_write_bytes,
                    elapsed_ms,
                ),
            )
        });
        let category = if process.pid == input.server_pid {
            "server"
        } else if input.sidecar_pid == Some(process.pid) {
            "resource-monitor"
        } else {
            "server-child"
        };
        let preserved = previous.filter(|_| !input.update_previous);
        let cpu_percent = match (preserved, previous) {
            (Some(previous), _) => previous.process.cpu_percent,
            (None, Some(_)) if elapsed_ms > 0.0 && elapsed_ms <= MAX_DELTA_INTERVAL_MS => {
                (cpu_delta / elapsed_ms) * 100.0
            }
            _ => finite_non_negative(process.cpu_percent),
        };
        let rate = |previous_rate: fn(&TelemetryProcess) -> f64, bytes: f64| match preserved {
            Some(previous) => previous_rate(&previous.process),
            None if elapsed_ms > 0.0 => finite_non_negative((bytes * 1_000.0) / elapsed_ms),
            None => 0.0,
        };
        let lower_name = process.name.to_lowercase();
        let mut child_pids = children.get(&process.pid).cloned().unwrap_or_default();
        child_pids.sort_unstable();
        let normalized_process = TelemetryProcess {
            pid: process.pid,
            start_time_ms: process.start_time_ms,
            ppid: process.ppid,
            child_pids,
            depth: depths.get(&process.pid).copied().unwrap_or(0),
            name: process.name.clone(),
            // Older monitors include arguments in command. Expose only names and fixed provider labels.
            command: if is_script_runtime(&lower_name) {
                provider_process_group(&process.name, &process.command)
                    .map_or_else(|| process.name.clone(), str::to_owned)
            } else {
                process.name.clone()
            },
            status: process.status.clone(),
            category,
            cpu_percent: finite_non_negative(cpu_percent),
            cpu_time_ms: process.cpu_time_ms,
            resident_bytes: process.resident_bytes,
            peak_resident_bytes: process
                .resident_bytes
                .max(0.0)
                .max(previous.map_or(0.0, |previous| previous.process.peak_resident_bytes)),
            virtual_bytes: process.virtual_bytes,
            io_read_bytes: process.io_read_bytes,
            io_write_bytes: process.io_write_bytes,
            io_read_bytes_per_second: rate(|p| p.io_read_bytes_per_second, read_delta),
            io_write_bytes_per_second: rate(|p| p.io_write_bytes_per_second, write_delta),
            io_semantics: process.io_semantics.clone(),
            run_time_ms: process.run_time_ms,
            first_seen_at: previous
                .map_or(sampled_at_ms, |previous| previous.process.first_seen_at),
            last_seen_at: sampled_at_ms,
        };
        deltas.push(ProcessDelta {
            identity_key: identity_key.clone(),
            category,
            cpu_time_ms: cpu_delta,
            io_read_bytes: read_delta,
            io_write_bytes: write_delta,
        });
        next_previous.push(identity_key);
        normalized.push(normalized_process);
    }

    let counters = if input.update_previous && input.accumulate_counters {
        let current: Vec<(String, &TelemetryProcess)> = next_previous
            .iter()
            .cloned()
            .zip(normalized.iter())
            .collect();
        apply_lifecycle_counters(input.counters, &deltas, &current, input.previous)
    } else {
        input.counters
    };
    let previous = input.update_previous.then(|| {
        next_previous
            .into_iter()
            .zip(normalized.iter())
            .map(|(key, process)| {
                (
                    key,
                    ProcessState {
                        process: process.clone(),
                        sampled_at_ms,
                    },
                )
            })
            .collect()
    });
    let ordered = order_process_tree(normalized, &root_pids);
    let groups = groups_of(&ordered, &counters);
    MergeResult {
        sampled_at_ms,
        processes: ordered,
        previous,
        counters,
        groups,
        deltas,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn sample(pid: i64, ppid: i64, name: &str, cpu_time_ms: f64) -> ProcessSample {
        ProcessSample {
            pid,
            ppid,
            start_time_ms: 1_000 + pid,
            run_time_ms: 5_000.0,
            name: name.into(),
            command: name.into(),
            status: "Running".into(),
            cpu_percent: 1.0,
            cpu_time_ms,
            resident_bytes: 100.0,
            virtual_bytes: 1_000.0,
            io_read_bytes: 0.0,
            io_write_bytes: 0.0,
            io_semantics: "storage".into(),
        }
    }

    pub fn snapshot(sequence: u64, at: i64, processes: Vec<ProcessSample>) -> MonitorSnapshot {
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

    #[test]
    fn categorizes_and_orders_the_server_tree() {
        let native = snapshot(
            1,
            10_000,
            vec![
                sample(30, 10, "bash", 0.0),
                sample(20, 10, "node", 0.0),
                sample(10, 1, "t3", 0.0),
                sample(40, 10, "t3-resource-monitor", 0.0),
                sample(50, 30, "sleep", 0.0),
            ],
        );
        let previous = HashMap::new();
        let merged = merge_processes(MergeInput {
            server_pid: 10,
            sidecar_pid: Some(40),
            fallback_sampled_at_ms: 0,
            native: Some(&native),
            previous: &previous,
            counters: Counters::default(),
            update_previous: true,
            accumulate_counters: true,
        });
        let order: Vec<(i64, &str, i64)> = merged
            .processes
            .iter()
            .map(|p| (p.pid, p.category, p.depth))
            .collect();
        assert_eq!(
            order,
            vec![
                (10, "server", 0),
                (20, "server-child", 1),
                (30, "server-child", 1),
                (50, "server-child", 2),
                (40, "resource-monitor", 1),
            ]
        );
        assert_eq!(merged.processes[0].child_pids, vec![20, 30, 40]);
        assert_eq!(merged.groups.backend.process_count, 4);
        assert_eq!(merged.groups.monitor.process_count, 1);
        assert_eq!(merged.groups.all_t3.process_starts, 5.0);
    }

    #[test]
    fn derives_cpu_percent_from_cpu_time_deltas() {
        let previous = HashMap::new();
        let first = snapshot(1, 10_000, vec![sample(10, 1, "t3", 1_000.0)]);
        let merged = merge_processes(MergeInput {
            server_pid: 10,
            sidecar_pid: None,
            fallback_sampled_at_ms: 0,
            native: Some(&first),
            previous: &previous,
            counters: Counters::default(),
            update_previous: true,
            accumulate_counters: true,
        });
        let baselines = merged.previous.unwrap();
        let second = snapshot(2, 12_000, vec![sample(10, 1, "t3", 2_000.0)]);
        let merged = merge_processes(MergeInput {
            server_pid: 10,
            sidecar_pid: None,
            fallback_sampled_at_ms: 0,
            native: Some(&second),
            previous: &baselines,
            counters: merged.counters,
            update_previous: true,
            accumulate_counters: true,
        });
        assert_eq!(merged.processes[0].cpu_percent, 50.0);
        assert_eq!(merged.processes[0].first_seen_at, 10_000);
        assert_eq!(merged.counters.backend.cpu_time_ms, 1_000.0);
    }

    #[test]
    fn labels_script_runtimes_by_provider() {
        assert_eq!(
            provider_process_group("node", "/x/claude-code/cli.js"),
            Some("claude")
        );
        assert_eq!(provider_process_group("codex", ""), Some("codex"));
        assert_eq!(provider_process_group("gemini", ""), Some("antigravity"));
        assert_eq!(provider_process_group("node.exe", "server.js"), None);
        assert_eq!(provider_process_group("bash", "claude"), None);
    }
}
