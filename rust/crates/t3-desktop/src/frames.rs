//! Automation-only frame logs: with `T3_DESKTOP_AUTOMATION` set, each recorded paint keeps when
//! it started and how long it took; the `frames` command summarizes and clears the logs.
//!
//! `TERMINAL` times the terminal grid's paint. `WINDOW` times a whole frame: from the
//! workspace's render (the first thing a frame builds) to the last element it paints.

use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

pub struct Log(Mutex<Vec<(Instant, Duration)>>);

pub static TERMINAL: Log = Log(Mutex::new(Vec::new()));
pub static WINDOW: Log = Log(Mutex::new(Vec::new()));

/// When the process started; the first painted frame is logged against it.
static LAUNCHED: OnceLock<Instant> = OnceLock::new();
static FIRST: Once = Once::new();

pub fn launched() {
    if enabled() {
        LAUNCHED.get_or_init(Instant::now);
    }
}

/// When the frame being built started (set by the workspace's render).
static FRAME_START: Mutex<Option<Instant>> = Mutex::new(None);

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| cfg!(automation) && std::env::var_os("T3_DESKTOP_AUTOMATION").is_some())
}

pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

impl Log {
    pub fn record(&self, start: Option<Instant>) {
        if let Some(start) = start
            && let Ok(mut log) = self.0.lock()
        {
            log.push((start, start.elapsed()));
        }
    }

    #[cfg(automation)]
    fn take(&self) -> Vec<(Instant, Duration)> {
        self.0
            .lock()
            .map(|mut log| std::mem::take(&mut *log))
            .unwrap_or_default()
    }
}

pub fn frame_started() {
    if let Some(now) = start()
        && let Ok(mut slot) = FRAME_START.lock()
    {
        *slot = Some(now);
    }
}

pub fn frame_painted() {
    if enabled() {
        if let Some(launched) = LAUNCHED.get() {
            FIRST.call_once(|| eprintln!("[frames] first after {:?}", launched.elapsed()));
        }
        let start = FRAME_START.lock().ok().and_then(|mut slot| slot.take());
        WINDOW.record(start);
    }
}

/// Frame intervals (between consecutive paints) and paint times, in ms, per log; clears them.
#[cfg(automation)]
pub fn summary() -> String {
    format!(
        "window {} | terminal {}",
        summarize(&WINDOW.take()),
        summarize(&TERMINAL.take())
    )
}

#[cfg(automation)]
fn summarize(log: &[(Instant, Duration)]) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let mut intervals: Vec<f64> = log.windows(2).map(|w| ms(w[1].0 - w[0].0)).collect();
    let mut paints: Vec<f64> = log.iter().map(|(_, d)| ms(*d)).collect();
    format!(
        "frames={} interval {} build {}",
        log.len(),
        percentiles(&mut intervals),
        percentiles(&mut paints)
    )
}

#[cfg(automation)]
fn percentiles(values: &mut [f64]) -> String {
    if values.is_empty() {
        return "-".into();
    }
    values.sort_by(f64::total_cmp);
    let at = |p: f64| values[((values.len() - 1) as f64 * p).round() as usize];
    format!(
        "p50={:.2} p95={:.2} p99={:.2} max={:.2}",
        at(0.5),
        at(0.95),
        at(0.99),
        at(1.0)
    )
}
