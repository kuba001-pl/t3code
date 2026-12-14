//! Automation-only frame log: with `T3_DESKTOP_AUTOMATION` set, each terminal paint records when
//! it started and how long it took; the `frames` command summarizes and clears the log.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static LOG: Mutex<Vec<(Instant, Duration)>> = Mutex::new(Vec::new());

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        cfg!(debug_assertions) && std::env::var_os("T3_DESKTOP_AUTOMATION").is_some()
    })
}

pub fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

pub fn record(start: Option<Instant>) {
    if let Some(start) = start
        && let Ok(mut log) = LOG.lock()
    {
        log.push((start, start.elapsed()));
    }
}

/// Frame intervals (between consecutive paints) and paint times, in ms; clears the log.
#[cfg(debug_assertions)]
pub fn summary() -> String {
    let log = LOG
        .lock()
        .map(|mut log| std::mem::take(&mut *log))
        .unwrap_or_default();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let mut intervals: Vec<f64> = log.windows(2).map(|w| ms(w[1].0 - w[0].0)).collect();
    let mut paints: Vec<f64> = log.iter().map(|(_, d)| ms(*d)).collect();
    format!(
        "frames={} interval {} paint {}",
        log.len(),
        percentiles(&mut intervals),
        percentiles(&mut paints)
    )
}

#[cfg(debug_assertions)]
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
