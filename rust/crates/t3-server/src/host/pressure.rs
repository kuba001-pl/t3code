//! Whether work on this machine is stalling, by cause (`HostResources.pressure`): sampled every
//! five seconds while someone listens, from Linux PSI, CPU idle time and free disk space. Agents
//! run in the server's own cgroup here, so no agent is ever named as the heaviest.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::watch;

use super::host_resources::{Cpu, disk_space, read, read_cpu, read_cpu_limit, server_cgroup};
use crate::SharedState;

const INTERVAL: Duration = Duration::from_secs(5);
/// Sampling stops while nobody listens; after a longer gap a problem may have come back anew.
const EPISODE_GAP: Duration = Duration::from_secs(30);
const CPU_SAMPLE_MAX_AGE: Duration = Duration::from_secs(30);
const MAX_UNREAD_SAMPLES: u32 = 6;
/// A level is left only well below where it was entered, so it does not flicker.
const EXIT_RATIO: f64 = 0.4;
const SATURATED_CPU_IDLE: f64 = 0.1;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
enum Level {
    #[default]
    None,
    Elevated,
    Severe,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Elevated => "elevated",
            Self::Severe => "severe",
        }
    }
}

/// In `HOST_PRESSURE_KINDS` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Levels {
    memory: Level,
    disk: Level,
    cpu: Level,
    io: Level,
}

/// What one sample read; `None` is unreadable.
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    memory_some: Option<f64>,
    memory_full: Option<f64>,
    cpu_some: Option<f64>,
    io_full: Option<f64>,
    load_per_cpu: Option<f64>,
    cpu_idle: Option<f64>,
    disk: Option<(u64, u64)>,
}

fn grade(previous: Level, value: Option<f64>, elevated: f64, severe: f64) -> Level {
    let Some(value) = value else {
        return Level::None;
    };
    let holds = |level: Level, threshold: f64| {
        value
            >= if previous >= level {
                threshold * EXIT_RATIO
            } else {
                threshold
            }
    };
    if holds(Level::Severe, severe) {
        Level::Severe
    } else if holds(Level::Elevated, elevated) {
        Level::Elevated
    } else {
        Level::None
    }
}

fn cpu_psi_level(previous: Level, cpu_some: f64) -> Level {
    grade(previous, Some(cpu_some), 25.0, 60.0)
}

/// Waiting work is CPU overload only while the CPUs are nearly all busy: load also counts disk
/// waits, and host PSI also counts a cgroup held at its own limit.
fn while_cpus_busy(previous: Level, level: Level, idle: f64) -> Level {
    let busy = |at: Level| {
        idle < if previous >= at {
            SATURATED_CPU_IDLE / EXIT_RATIO
        } else {
            SATURATED_CPU_IDLE
        }
    };
    if level == Level::Severe && busy(Level::Severe) {
        Level::Severe
    } else if level != Level::None && busy(Level::Elevated) {
        Level::Elevated
    } else {
        Level::None
    }
}

fn disk_level(previous: Level, (free, total): (u64, u64)) -> Level {
    let (free, total) = (free as f64, total as f64);
    let below = |level: Level, limit: f64| {
        free < if previous >= level {
            limit * 1.25
        } else {
            limit
        }
    };
    if below(Level::Severe, (5.0 * GIB).min(total * 0.05)) {
        Level::Severe
    } else if below(Level::Elevated, (20.0 * GIB).min(total * 0.15)) {
        Level::Elevated
    } else {
        Level::None
    }
}

/// `nextPressureLevels`: an unreadable kind keeps its level.
fn next_levels(previous: Levels, sample: &Sample) -> Levels {
    let memory = if sample.memory_some.is_some() || sample.memory_full.is_some() {
        grade(previous.memory, sample.memory_some, 10.0, f64::INFINITY).max(grade(
            previous.memory,
            sample.memory_full,
            2.0,
            10.0,
        ))
    } else {
        previous.memory
    };
    let cpu = match (sample.cpu_some, sample.load_per_cpu, sample.cpu_idle) {
        (Some(some), _, None) => cpu_psi_level(previous.cpu, some),
        (Some(some), _, Some(idle)) => {
            while_cpus_busy(previous.cpu, cpu_psi_level(previous.cpu, some), idle)
        }
        (None, Some(load), Some(idle)) => while_cpus_busy(
            previous.cpu,
            grade(previous.cpu, Some(load), 1.5, 3.0),
            idle,
        ),
        _ => previous.cpu,
    };
    Levels {
        memory,
        cpu,
        io: match sample.io_full {
            None => previous.io,
            full => grade(previous.io, full, 10.0, 30.0),
        },
        disk: sample
            .disk
            .map_or(previous.disk, |disk| disk_level(previous.disk, disk)),
    }
}

/// A PSI file's `some` or `full` average, in percent.
fn psi_average(text: &str, kind: &str, window: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix(kind)?.strip_prefix(' '))?
        .split_whitespace()
        .find_map(|field| field.strip_prefix(window)?.strip_prefix('='))?
        .parse()
        .ok()
}

/// Up to about an eighth coarser, so ordinary growth does not push an update every sample.
fn round_coarsely(bytes: u64) -> u64 {
    if bytes == 0 {
        return 0;
    }
    let step = 1u64 << bytes.ilog2().saturating_sub(3).max(20);
    bytes.div_ceil(step) * step
}

type Limit = (Option<f64>, Option<f64>);

/// CPU time so far on the CPUs the server may use, and what the cgroups that hold it used.
struct CpuReading {
    cpu: Cpu,
    /// Cgroups above the server's that have a `cpu.max`, by path.
    ancestors: HashMap<String, Limit>,
}

fn read_server_cpu(cgroup: Option<&str>) -> Option<CpuReading> {
    let mut ancestors = HashMap::new();
    let mut parent = cgroup.and_then(|path| path.rsplit_once('/'));
    while let Some((path, _)) = parent.filter(|(path, _)| path.len() >= CGROUP_ROOT.len()) {
        let limit = read_cpu_limit(Some(path));
        if limit.0.is_some() {
            ancestors.insert(path.to_owned(), limit);
        }
        parent = path.rsplit_once('/');
    }
    Some(CpuReading {
        cpu: read_cpu(cgroup)?,
        ancestors,
    })
}

/// `cpuIdleBetween`: a cgroup at its quota has no CPU left however idle the host is, so the
/// smallest idle share among the host and those cgroups counts.
fn cpu_idle_between(before: Option<&CpuReading>, after: Option<&CpuReading>) -> Option<f64> {
    let (before, after) = (before?, after?);
    let elapsed = after.cpu.at.duration_since(before.cpu.at);
    if elapsed > CPU_SAMPLE_MAX_AGE
        || before.cpu.count != after.cpu.count
        || after.cpu.total <= before.cpu.total
        || after.cpu.idle < before.cpu.idle
    {
        return None;
    }
    let micros = elapsed.as_millis() as f64 * 1000.0;
    let idle_under = |earlier: Option<Limit>, (quota, usage): Limit| match (quota, usage, earlier) {
        (Some(quota), Some(usage), Some((_, Some(earlier)))) if micros > 0.0 => {
            1.0 - (usage - earlier) / micros / quota.min(after.cpu.count as f64)
        }
        _ => 1.0,
    };
    let host = (after.cpu.idle - before.cpu.idle) / (after.cpu.total - before.cpu.total);
    let own = idle_under(
        Some((before.cpu.quota, before.cpu.usage)),
        (after.cpu.quota, after.cpu.usage),
    );
    let lowest = after
        .ancestors
        .iter()
        .map(|(path, limit)| idle_under(before.ancestors.get(path).copied(), *limit))
        .fold(host.min(own), f64::min);
    Some(lowest.max(0.0))
}

#[derive(Default)]
struct Sampler {
    levels: Levels,
    /// When each severe kind became severe, epoch milliseconds, by kind.
    severe_since: HashMap<&'static str, i64>,
    sampled_at: Option<Instant>,
    /// Samples in a row that could not read a kind: memory, cpu, io, disk.
    unread: [u32; 4],
    cpu: Option<CpuReading>,
}

impl Sampler {
    /// `samplePressure`. Blocks, up to 200 ms while there is no CPU reading to compare with.
    fn sample(&mut self, dirs: &[String]) -> Value {
        let own = server_cgroup();
        let cgroup_file = |name: &str| {
            own.as_ref()
                .map(|cgroup| read(format!("{cgroup}/{name}")))
                .filter(|text| !text.is_empty())
        };
        // The server's cgroup holds the agents too; host PSI also counts other cgroups stalled at
        // their own limits, and threads idling on io_uring as stalled with the disk idle.
        let memory_psi =
            cgroup_file("memory.pressure").unwrap_or_else(|| read("/proc/pressure/memory"));
        let io_psi = cgroup_file("io.pressure")
            .or_else(|| {
                Some(read(format!("{CGROUP_ROOT}/io.pressure"))).filter(|text| !text.is_empty())
            })
            .unwrap_or_else(|| read("/proc/pressure/io"));
        let cpu_some = psi_average(&read("/proc/pressure/cpu"), "some", "avg60");
        let load_per_cpu = cpu_some.is_none().then(load_per_cpu).flatten();
        let checks_cpus =
            cpu_some.is_some_and(|some| cpu_psi_level(self.levels.cpu, some) != Level::None);
        let mut reading = if load_per_cpu.is_some() {
            read_server_cpu(None)
        } else if checks_cpus {
            read_server_cpu(own.as_deref())
        } else {
            None
        };
        let mut cpu_idle = cpu_idle_between(self.cpu.as_ref(), reading.as_ref());
        if checks_cpus && cpu_idle.is_none() {
            let earlier = reading;
            std::thread::sleep(Duration::from_millis(200));
            reading = read_server_cpu(own.as_deref());
            cpu_idle = cpu_idle_between(earlier.as_ref(), reading.as_ref());
        }
        self.cpu = reading;
        let sample = Sample {
            memory_some: psi_average(&memory_psi, "some", "avg10"),
            memory_full: psi_average(&memory_psi, "full", "avg10"),
            cpu_some,
            io_full: psi_average(&io_psi, "full", "avg60"),
            load_per_cpu,
            cpu_idle,
            disk: self.worst_disk(dirs),
        };
        self.grade(&sample)
    }

    /// The volume under the most pressure, so a severe small one is not hidden by a larger one.
    fn worst_disk(&self, dirs: &[String]) -> Option<(u64, u64)> {
        let rank = |disk: (u64, u64)| disk_level(self.levels.disk, disk);
        dirs.iter()
            .filter_map(|dir| disk_space(dir))
            .reduce(|chosen, disk| {
                let worse =
                    rank(disk) > rank(chosen) || (rank(disk) == rank(chosen) && disk.0 < chosen.0);
                if worse { disk } else { chosen }
            })
    }

    fn grade(&mut self, sample: &Sample) -> Value {
        let unreadable = [
            sample.memory_some.is_none() && sample.memory_full.is_none(),
            sample.cpu_some.is_none()
                && (sample.load_per_cpu.is_none() || sample.cpu_idle.is_none()),
            sample.io_full.is_none(),
            sample.disk.is_none(),
        ];
        for (count, unreadable) in self.unread.iter_mut().zip(unreadable) {
            *count = if unreadable { *count + 1 } else { 0 };
        }
        // A vanished mount must not leave a warning up long after it ended.
        let graded = next_levels(self.levels, sample);
        let known = |index: usize, level: Level| {
            if self.unread[index] >= MAX_UNREAD_SAMPLES {
                Level::None
            } else {
                level
            }
        };
        self.levels = Levels {
            memory: known(0, graded.memory),
            cpu: known(1, graded.cpu),
            io: known(2, graded.io),
            disk: known(3, graded.disk),
        };
        let (levels, now) = (self.levels, crate::time::now_ms());
        let unwatched = self
            .sampled_at
            .is_none_or(|sampled_at| sampled_at.elapsed() > EPISODE_GAP);
        self.sampled_at = Some(Instant::now());
        let mut since = Map::new();
        for (kind, level) in [
            ("memory", levels.memory),
            ("disk", levels.disk),
            ("cpu", levels.cpu),
            ("io", levels.io),
        ] {
            if level != Level::Severe {
                self.severe_since.remove(kind);
                continue;
            }
            let started = self.severe_since.entry(kind).or_insert(now);
            if unwatched {
                *started = now;
            }
            since.insert(kind.into(), json!(started));
        }
        let free = sample.disk.filter(|_| levels.disk != Level::None);
        json!({
            "memory": levels.memory.name(),
            "cpu": levels.cpu.name(),
            "io": levels.io.name(),
            "disk": levels.disk.name(),
            "diskFreeBytes": free.map(|(free, _)| round_coarsely(free)),
            "heaviestAgents": [],
            "severeSince": since,
        })
    }
}

fn load_per_cpu() -> Option<f64> {
    let load: f64 = read("/proc/loadavg")
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    Some(load / cpus as f64)
}

/// The one sampling loop its listeners share.
struct Shared {
    latest: watch::Receiver<Value>,
    listeners: usize,
    task: tokio::task::AbortHandle,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
static SAMPLER: Mutex<Option<Sampler>> = Mutex::new(None);

/// A listener's changes: the latest pressure first, then one value per change.
pub struct Pressure {
    changes: watch::Receiver<Value>,
}

impl Pressure {
    pub async fn next(&mut self) -> Option<Value> {
        loop {
            self.changes.changed().await.ok()?;
            let latest = self.changes.borrow_and_update().clone();
            if !latest.is_null() {
                return Some(latest);
            }
        }
    }
}

impl Drop for Pressure {
    fn drop(&mut self) {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = shared.as_mut() {
            running.listeners -= 1;
            if running.listeners == 0 {
                running.task.abort();
                *shared = None;
            }
        }
    }
}

pub fn subscribe(state: &SharedState) -> Pressure {
    let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    let running = shared.get_or_insert_with(|| {
        let base = &state.config.base_dir;
        let mut dirs = vec![base.display().to_string()];
        let worktrees = base.join("worktrees").display().to_string();
        if !dirs.contains(&worktrees) {
            dirs.push(worktrees);
        }
        let (tx, latest) = watch::channel(Value::Null);
        let task = tokio::spawn(async move {
            loop {
                let dirs = dirs.clone();
                let sampled = tokio::task::spawn_blocking(move || {
                    SAMPLER
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert_default()
                        .sample(&dirs)
                })
                .await;
                if let Ok(sampled) = sampled {
                    tx.send_if_modified(|latest| {
                        let changed = *latest != sampled;
                        *latest = sampled;
                        changed
                    });
                }
                tokio::time::sleep(INTERVAL).await;
            }
        });
        Shared {
            latest,
            listeners: 0,
            task: task.abort_handle(),
        }
    });
    running.listeners += 1;
    let mut changes = running.latest.clone();
    changes.mark_changed();
    Pressure { changes }
}

/// `readPressure`: the latest pressure, sampled once when nobody listens.
pub async fn read_pressure(state: &SharedState) -> Value {
    subscribe(state).next().await.unwrap_or_else(|| {
        json!({"memory": "none", "cpu": "none", "io": "none", "disk": "none",
            "diskFreeBytes": null, "heaviestAgents": []})
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_holds_until_well_below_its_threshold() {
        let text = "some avg10=1.50 avg60=0.20 avg300=0.00 total=1\nfull avg10=0.00 avg60=12.00 avg300=0 total=0\n";
        assert_eq!(psi_average(text, "some", "avg10"), Some(1.5));
        let io = |previous, io_full| {
            let sample = Sample {
                io_full: Some(io_full),
                ..Sample::default()
            };
            let previous = Levels {
                io: previous,
                ..Levels::default()
            };
            next_levels(previous, &sample).io
        };
        assert_eq!(io(Level::None, 12.0), Level::Elevated);
        assert_eq!(io(Level::Severe, 12.0), Level::Severe);
        assert_eq!(io(Level::Severe, 11.0), Level::Elevated);
        assert_eq!(io(Level::Elevated, 3.0), Level::None);
    }
}
