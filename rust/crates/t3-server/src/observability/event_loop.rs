//! `observability/EventLoopMonitor.ts`: notices when this process could not run its tasks for a
//! while, so that a client can tell an overloaded machine from a lost connection.
//!
//! Node samples its loop's delay; here a task on the server's runtime measures how late its own
//! timer comes. Tokio's clock stands still while the machine sleeps, so a sleep is no stall.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TICK: Duration = Duration::from_secs(1);
/// Startup work is an expected stall.
const WARM_UP: Duration = Duration::from_secs(30);
const STALL: Duration = Duration::from_secs(2);
/// Long enough that people felt it; shorter ones are only logged.
const NOTICEABLE: Duration = Duration::from_secs(5);
/// Clients show what they get, so an old stall must not explain a new drop.
const NOTICEABLE_FOR: Duration = Duration::from_secs(5 * 60);
const LOG_MAX_BYTES: u64 = 256 * 1024;

#[derive(Default)]
struct Latest {
    last_tick: Option<Instant>,
    stall: Option<(Instant, Value)>,
}

pub struct EventLoopMonitor {
    latest: Mutex<Latest>,
    log: PathBuf,
}

#[derive(Default, Clone, Copy)]
struct Usage {
    user_ms: u64,
    system_ms: u64,
    major_faults: u64,
    minor_faults: u64,
    involuntary_switches: u64,
    resident_bytes: u64,
}

impl Usage {
    /// Zeros where the system does not have `/proc`.
    fn now() -> Self {
        let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
        let stat = read("/proc/self/stat");
        // The command, the second field, may hold spaces; what follows it is numbered from three.
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.split_whitespace().collect())
            .unwrap_or_default();
        let field = |number: usize| -> u64 {
            fields
                .get(number - 3)
                .and_then(|text| text.parse().ok())
                .unwrap_or_default()
        };
        let status = read("/proc/self/status");
        let named = |name: &str| -> u64 {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
                .unwrap_or_default()
        };
        // Linux counts these in hundredths of a second for every program.
        Self {
            user_ms: field(14) * 10,
            system_ms: field(15) * 10,
            major_faults: field(12),
            minor_faults: field(10),
            involuntary_switches: named("nonvoluntary_ctxt_switches:"),
            resident_bytes: named("VmRSS:") * 1024,
        }
    }
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// As JavaScript writes it: a whole number has no fraction.
fn rounded(value: f64, steps: f64) -> Value {
    let value = (value * steps).round() / steps;
    if value.fract() == 0.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

impl EventLoopMonitor {
    pub fn new(trace_path: &Path) -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::default(),
            log: trace_path.with_file_name("event-loop-stalls.ndjson"),
        })
    }

    pub fn start(self: &Arc<Self>) {
        let monitor = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(WARM_UP).await;
            loop {
                let before = Usage::now();
                let started = Instant::now();
                monitor.lock().last_tick = Some(started);
                tokio::time::sleep(TICK).await;
                let late = started.elapsed().saturating_sub(TICK);
                if late > STALL {
                    monitor.record(late, before, Usage::now());
                }
            }
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, late: Duration, before: Usage, after: Usage) {
        let time = crate::time::now_iso();
        let delay = milliseconds(late);
        self.notice(late, &time);
        let since = |value: fn(&Usage) -> u64| value(&after).saturating_sub(value(&before));
        let cpu = since(|u| u.user_ms) + since(|u| u.system_ms);
        // Several threads can be busy at once; a loop is at most fully used.
        let used = (cpu as f64 / milliseconds(late + TICK) as f64).min(1.0);
        let line = json!({
            "time": time,
            "delayMaxMs": delay,
            "utilization": rounded(used, 100.0),
            "cpuUserMs": since(|u| u.user_ms),
            "cpuSystemMs": since(|u| u.system_ms),
            "majorPageFaults": since(|u| u.major_faults),
            "minorPageFaults": since(|u| u.minor_faults),
            "involuntaryContextSwitches": since(|u| u.involuntary_switches),
            "rssMb": (after.resident_bytes + 512 * 1024) / (1024 * 1024),
        });
        eprintln!("event loop stalled for {delay} ms");
        if let Err(error) = self.write(&line) {
            eprintln!("event loop stall log write failed: {error}");
        }
    }

    fn notice(&self, late: Duration, time: &str) {
        if late < NOTICEABLE {
            return;
        }
        let mut stall = json!({"detectedAt": time, "durationMs": milliseconds(late)});
        let load = std::fs::read_to_string("/proc/loadavg").ok();
        let load = load.and_then(|text| text.split(' ').next()?.parse::<f64>().ok());
        if let Some(load) = load.filter(|load| *load > 0.0) {
            stall["loadAverage"] = rounded(load, 10.0);
        }
        stall["cpuCount"] = json!(std::thread::available_parallelism().map_or(1, usize::from));
        self.lock().stall = Some((Instant::now(), stall));
    }

    fn write(&self, line: &Value) -> std::io::Result<()> {
        use std::io::Write as _;
        let size = std::fs::metadata(&self.log).map_or(0, |file| file.len());
        let text = format!("{line}\n");
        if size > 0 && size + text.len() as u64 > LOG_MAX_BYTES {
            let mut kept = self.log.clone().into_os_string();
            kept.push(".1");
            std::fs::rename(&self.log, kept)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)?
            .write_all(text.as_bytes())
    }

    /// `latestNoticeableStall`: the last stall of five seconds or more, seen in the last five
    /// minutes, including one that ended just before this client came back.
    pub fn latest_noticeable_stall(&self) -> Option<Value> {
        let last_tick = self.lock().last_tick;
        if let Some(late) = last_tick.and_then(|tick| tick.elapsed().checked_sub(TICK)) {
            self.notice(late, &crate::time::now_iso());
        }
        let latest = self.lock();
        let (seen, stall) = latest.stall.as_ref()?;
        (seen.elapsed() <= NOTICEABLE_FOR).then(|| stall.clone())
    }
}
