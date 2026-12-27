//! The summary scan (`UsageService.scanSummary`): list transcripts, reuse parses of unchanged
//! files, keep what falls in the window, price and bucket it, and describe each source.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use super::aggregate::{
    Aggregator, DayFormatter, HourlyWindow, ModelFilter, Options, resolve_aliases, timestamp_filter,
};
use super::pricing::{RateTable, override_table};
use super::reader::{self, Parsed, parse_file};
use super::record::{Provider, Record};
use super::sources::{self, Dir};
use crate::time::parse_iso;

const MTIME_SLACK_MS: i64 = 36 * 60 * 60 * 1000;
const DAY_MS: i64 = 86_400_000;
const MAX_PARSE_THREADS: usize = 8;

/// A parsed transcript, reused while its size and modification time stay put.
struct CachedFile {
    size: u64,
    mtime_ms: f64,
    provider: Provider,
    parsed: Arc<Parsed>,
}

#[derive(Default)]
pub struct FileCache(Mutex<HashMap<String, CachedFile>>);

pub struct Window {
    pub since_day: String,
    pub until_day: String,
    pub time_zone: String,
    pub hourly: Option<HourlyWindow>,
    pub filter: Option<ModelFilter>,
}

impl Window {
    /// Files older than this cannot hold usage for the window.
    pub fn start_ms(&self) -> i64 {
        self.hourly
            .map_or_else(|| day_start_ms(&self.since_day), |hourly| hourly.since_ms)
            - MTIME_SLACK_MS
    }

    pub fn end_ms(&self) -> i64 {
        self.hourly.map_or_else(
            || day_start_ms(&self.until_day) + DAY_MS + MTIME_SLACK_MS,
            |hourly| hourly.until_ms,
        )
    }
}

/// `Date.parse("YYYY-MM-DDT00:00:00Z")`; days past a month's end roll over.
pub fn day_start_ms(day: &str) -> i64 {
    let part =
        |range: std::ops::Range<usize>| day.get(range).and_then(|text| text.parse::<i64>().ok());
    match (part(0..4), part(5..7), part(8..10)) {
        (Some(year), Some(month), Some(date)) => {
            super::tz::days_from_civil(year, month, 1) * DAY_MS + (date - 1) * DAY_MS
        }
        _ => 0,
    }
}

/// Whether `YYYY-MM-DD` names a date `Date.parse` accepts.
pub fn is_valid_day(day: &str) -> bool {
    let part =
        |range: std::ops::Range<usize>| day.get(range).and_then(|text| text.parse::<i64>().ok());
    matches!((part(5..7), part(8..10)), (Some(1..=12), Some(1..=31)))
}

pub struct FileData {
    /// Every record the file holds, whatever the window.
    pub parsed: Arc<Parsed>,
    /// Records that can count in the window (keyed ones always can: they claim their key).
    pub records: Vec<Record>,
    /// Malformed-record timestamps inside the window.
    pub malformed: usize,
}

pub struct DirData {
    pub provider: Provider,
    pub dir: String,
    pub volume_id: String,
    pub files: Option<Vec<FileData>>,
    pub status: Option<&'static str>,
    pub message: Option<String>,
}

fn parse_all(
    cache: &FileCache,
    provider: Provider,
    files: &[reader::TranscriptFile],
) -> Vec<Option<Arc<Parsed>>> {
    let mut results: Vec<Option<Arc<Parsed>>> = vec![None; files.len()];
    let mut to_parse: Vec<usize> = Vec::new();
    {
        let held = cache.0.lock().expect("usage file cache");
        for (index, file) in files.iter().enumerate() {
            match held.get(&file.path) {
                Some(entry)
                    if entry.size == file.size
                        && entry.mtime_ms == file.mtime_ms
                        && entry.provider == provider =>
                {
                    results[index] = Some(entry.parsed.clone());
                }
                _ => to_parse.push(index),
            }
        }
    }
    if to_parse.is_empty() {
        return results;
    }
    let threads = std::thread::available_parallelism()
        .map_or(4, usize::from)
        .clamp(1, MAX_PARSE_THREADS);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let parsed: Mutex<Vec<(usize, Option<Parsed>)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let slot = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&index) = to_parse.get(slot) else {
                        break;
                    };
                    let outcome = parse_file(&files[index].path, provider);
                    parsed.lock().expect("parsed files").push((index, outcome));
                }
            });
        }
    });
    let mut held = cache.0.lock().expect("usage file cache");
    for (index, outcome) in parsed.into_inner().expect("parsed files") {
        let Some(outcome) = outcome else {
            continue;
        };
        let file = &files[index];
        let outcome = Arc::new(outcome);
        held.insert(
            file.path.clone(),
            CachedFile {
                size: file.size,
                mtime_ms: file.mtime_ms,
                provider,
                parsed: outcome.clone(),
            },
        );
        results[index] = Some(outcome);
    }
    results
}

/// Lists and parses one folder, keeping only what can count in the window.
fn scan_dir(cache: &FileCache, source: &Dir, window: &Window, formatter: &DayFormatter) -> DirData {
    let identity = |files, status, message| DirData {
        provider: source.provider,
        dir: source.dir.clone(),
        volume_id: source.volume_id.clone(),
        files,
        status,
        message,
    };
    if std::fs::metadata(&source.dir).is_err() {
        return identity(None, None, None);
    }
    let listing = reader::list_files(&source.dir, source.provider, window.start_ms() as f64);
    let parsed = parse_all(cache, source.provider, &listing.files);
    let unread = listing.failed_paths + parsed.iter().filter(|file| file.is_none()).count();
    let in_window = timestamp_filter(
        formatter,
        &window.since_day,
        &window.until_day,
        window.hourly,
    );
    let mut files = Vec::new();
    for file in parsed.into_iter().flatten() {
        let records: Vec<Record> = file
            .records
            .iter()
            .chain(&file.tail_records)
            .filter(|record| record.dedupe_key.is_some() || in_window(record.timestamp_ms))
            .cloned()
            .collect();
        let malformed = file.malformed.iter().filter(|at| in_window(**at)).count();
        files.push(FileData {
            parsed: file,
            records,
            malformed,
        });
    }
    let (status, message) = if unread > 0 {
        (
            Some("partial"),
            Some(format!(
                "{unread} transcript path(s) could not be read; usage may be incomplete."
            )),
        )
    } else {
        (None, None)
    };
    identity(Some(files), status, message)
}

pub fn scan_dirs(
    cache: &FileCache,
    settings: &Map<String, Value>,
    muse_dirs: &[String],
    window: &Window,
) -> Vec<DirData> {
    let formatter = DayFormatter::new(&window.time_zone);
    sources::transcript_dirs(settings, muse_dirs)
        .iter()
        .map(|source| scan_dir(cache, source, window, &formatter))
        .chain(
            sources::opencode_dirs(settings)
                .into_iter()
                .map(|source| scan_opencode(source, window, &formatter)),
        )
        .collect()
}

fn scan_opencode(source: Dir, window: &Window, formatter: &DayFormatter) -> DirData {
    let scan = super::opencode::scan(&source.dir, window.start_ms());
    let in_window = timestamp_filter(
        formatter,
        &window.since_day,
        &window.until_day,
        window.hourly,
    );
    let files = scan.files.map(|files| {
        files
            .into_iter()
            .map(|parsed| FileData {
                records: parsed
                    .records
                    .iter()
                    .filter(|record| record.dedupe_key.is_some() || in_window(record.timestamp_ms))
                    .cloned()
                    .collect(),
                parsed: Arc::new(parsed),
                malformed: 0,
            })
            .collect()
    });
    DirData {
        provider: source.provider,
        dir: source.dir,
        volume_id: source.volume_id,
        files,
        status: scan.message.is_some().then_some("partial"),
        message: scan.message,
    }
}

/// The rate-table names the scan will price, as `UsageAggregator` resolves them.
pub fn rate_models(
    dirs: &[DirData],
    aliases: &HashMap<String, String>,
    overrides: &RateTable,
) -> HashSet<String> {
    let mut models = HashSet::new();
    for file in dirs.iter().flat_map(|dir| dir.files.iter().flatten()) {
        for record in &file.records {
            let alias = aliases.get(record.model.as_ref());
            let model = alias.map_or(record.model.as_ref(), String::as_str);
            if overrides.has(model.trim()) {
                continue;
            }
            models.insert(match alias {
                None => record.rate_model.as_deref().unwrap_or(model).to_owned(),
                Some(_) => record
                    .provider
                    .rate_model(model)
                    .unwrap_or(model)
                    .to_owned(),
            });
        }
    }
    models
}

pub struct Outcome {
    pub buckets: Vec<Value>,
    pub sources: Vec<Value>,
}

pub struct Prices<'a> {
    pub rates: &'a RateTable,
    pub overrides: &'a Value,
    pub aliases: &'a Value,
}

/// What a file's records say about how it relates to other files.
struct FileMeta {
    keys: Vec<Arc<str>>,
    sessions: Vec<Arc<str>>,
    has_tail: bool,
    unresolved_tier: bool,
}

fn file_meta(parsed: &Parsed) -> FileMeta {
    let mut keys: Vec<Arc<str>> = Vec::new();
    let mut seen_keys: HashSet<Arc<str>> = HashSet::new();
    let mut sessions: Vec<Arc<str>> = Vec::new();
    let mut seen_sessions: HashSet<Arc<str>> = HashSet::new();
    let mut unresolved_tier = false;
    for record in parsed.records.iter().chain(&parsed.tail_records) {
        if let Some(key) = &record.dedupe_key
            && seen_keys.insert(key.clone())
        {
            keys.push(key.clone());
        }
        if !record.session_id.is_empty() && seen_sessions.insert(record.session_id.clone()) {
            sessions.push(record.session_id.clone());
        }
        unresolved_tier |= record.unresolved_tier_turn.is_some();
    }
    FileMeta {
        keys,
        sessions,
        has_tail: !parsed.tail_records.is_empty(),
        unresolved_tier,
    }
}

fn is_kept(file: &FileData) -> bool {
    !file.records.is_empty() || file.malformed > 0
}

/// Prices and buckets the scanned records and describes each source directory.
pub fn aggregate(dirs: &[DirData], window: &Window, prices: &Prices, host_id: &str) -> Outcome {
    let overrides = override_table(prices.overrides);
    let aliases = resolve_aliases(prices.aliases);
    let mut aggregator = Aggregator::new(Options {
        time_zone: &window.time_zone,
        since_day: &window.since_day,
        until_day: &window.until_day,
        hourly: window.hourly,
        rates: prices.rates,
        overrides: &overrides,
        aliases: &aliases,
        filter: window.filter.as_ref(),
    });
    let is_daily = window.hourly.is_none();
    let metas: Vec<Vec<FileMeta>> = dirs
        .iter()
        .map(|dir| {
            dir.files
                .iter()
                .flatten()
                .map(|file| file_meta(&file.parsed))
                .collect()
        })
        .collect();
    let mut key_counts: HashMap<&Arc<str>, u32> = HashMap::new();
    for meta in metas.iter().flatten() {
        for key in &meta.keys {
            *key_counts.entry(key).or_insert(0) += 1;
        }
    }
    let shared = shared_sessions(dirs, &metas);
    let mut sources = Vec::new();
    for (dir, dir_metas) in dirs.iter().zip(&metas) {
        let mut scanned_files = 0usize;
        let mut skipped_files = 0usize;
        let mut malformed_records = 0usize;
        let mut sessions: HashSet<Arc<str>> = HashSet::new();
        for (file, meta) in dir.files.iter().flatten().zip(dir_metas) {
            if !is_kept(file) {
                continue;
            }
            malformed_records += file.malformed;
            let isolated = !meta.has_tail
                && !meta.unresolved_tier
                && meta.keys.iter().all(|key| key_counts.get(key) == Some(&1));
            let cross_file = dir.provider.shares_sessions_across_files()
                && meta.sessions.iter().any(|session| shared.contains(session));
            if is_daily && isolated && !cross_file {
                // An isolated file's usage per day is summed once and added to the buckets.
                let (buckets, raw_days) = aggregator.pre_aggregate(&file.parsed.records);
                let relevant = !meta.keys.is_empty()
                    || raw_days
                        .iter()
                        .any(|day| *day >= window.since_day && *day <= window.until_day);
                if !relevant {
                    skipped_files += 1;
                    continue;
                }
                scanned_files += 1;
                for bucket in &buckets {
                    if aggregator.add_pre_aggregated(bucket, &dir.dir) {
                        sessions.extend(bucket.sessions().cloned());
                    }
                }
                continue;
            }
            if file.records.is_empty() {
                skipped_files += 1;
                continue;
            }
            scanned_files += 1;
            let mut occurrences: HashMap<String, usize> = HashMap::new();
            for record in &file.records {
                let shares = record.provider.shares_sessions_across_files()
                    && shared.contains(record.session_id.as_ref());
                let counted = if shares {
                    // Dedupe moved copies but retain repeated equal events within a file.
                    let key = format!(
                        "{}\0{}\0{}\0{}\0{:?}",
                        record.provider.name(),
                        record.session_id,
                        record.timestamp_ms,
                        record.model,
                        record.totals
                    );
                    let occurrence = occurrences.entry(key.clone()).or_insert(0);
                    *occurrence += 1;
                    let mut keyed = record.clone();
                    keyed.dedupe_key = Some(Arc::from(format!("{key}:{occurrence}")));
                    aggregator.add(&keyed, &dir.dir)
                } else {
                    aggregator.add(record, &dir.dir)
                };
                if counted && !record.session_id.is_empty() {
                    sessions.insert(record.session_id.clone());
                }
            }
        }
        sources.push(source_json(
            dir,
            host_id,
            scanned_files,
            skipped_files,
            malformed_records,
            sessions.len(),
        ));
    }
    Outcome {
        buckets: aggregator.finish(),
        sources,
    }
}

/// Sessions seen in more than one kept file need cross-file dedupe.
fn shared_sessions(dirs: &[DirData], metas: &[Vec<FileMeta>]) -> HashSet<Arc<str>> {
    let mut first_file: HashMap<&Arc<str>, usize> = HashMap::new();
    let mut shared = HashSet::new();
    let mut index = 0;
    for (dir, dir_metas) in dirs.iter().zip(metas) {
        if !dir.provider.shares_sessions_across_files() {
            continue;
        }
        for (file, meta) in dir.files.iter().flatten().zip(dir_metas) {
            if !is_kept(file) {
                continue;
            }
            for session in &meta.sessions {
                match first_file.get(session) {
                    None => {
                        first_file.insert(session, index);
                    }
                    Some(first) if *first != index => {
                        shared.insert(session.clone());
                    }
                    Some(_) => {}
                }
            }
            index += 1;
        }
    }
    shared
}

fn source_json(
    dir: &DirData,
    host_id: &str,
    scanned: usize,
    skipped: usize,
    malformed: usize,
    distinct_sessions: usize,
) -> Value {
    let status = if dir.files.is_none() && scanned == 0 {
        "missing"
    } else if malformed > 0 {
        match dir.status {
            None | Some("ok") => "partial",
            Some(status) => status,
        }
    } else {
        dir.status.unwrap_or("ok")
    };
    let base_message = dir.message.clone().or_else(|| {
        dir.files
            .is_none()
            .then(|| "No transcript directory on this environment.".to_owned())
    });
    let message = if malformed > 0 {
        let warning = format!(
            "{malformed} malformed or inconsistent usage record(s) were skipped; usage may be incomplete."
        );
        Some(match base_message {
            Some(base) => format!("{base} {warning}"),
            None => warning,
        })
    } else {
        base_message
    };
    json!({
        "fingerprint": {
            "hostId": host_id,
            "provider": dir.provider.name(),
            "resolvedHomePath": dir.dir,
            "volumeId": dir.volume_id,
        },
        "status": status,
        "scannedFiles": scanned,
        "skippedFiles": skipped,
        "malformedRecords": malformed,
        "distinctSessions": distinct_sessions,
        "message": message,
    })
}

pub fn hourly_window(
    since: Option<&str>,
    until: Option<&str>,
) -> Result<HourlyWindow, &'static str> {
    const MAX_MS: i64 = DAY_MS;
    let (Some(since), Some(until)) = (since.and_then(parse_iso), until.and_then(parse_iso)) else {
        return Err("Hourly usage requires valid sinceTime and untilTime instants");
    };
    let duration = until - since;
    if duration <= 0 || duration > MAX_MS {
        return Err("Hourly usage window must be greater than zero and at most 24 hours");
    }
    Ok(HourlyWindow {
        since_ms: since,
        until_ms: until,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn claude_line(id: u32, day: &str, output: u32) -> String {
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{day}T10:00:00Z\",\"requestId\":\"req_{id}\",\
             \"sessionId\":\"session-{id}\",\"message\":{{\"id\":\"msg_{id}\",\"model\":\"claude-fable-5\",\
             \"usage\":{{\"input_tokens\":10,\"output_tokens\":{output}}}}}}}\n"
        )
    }

    fn window() -> Window {
        Window {
            since_day: "2026-08-01".into(),
            until_day: "2026-08-31".into(),
            time_zone: "UTC".into(),
            hourly: None,
            filter: None,
        }
    }

    #[test]
    fn day_arithmetic_matches_date_parse() {
        assert_eq!(
            day_start_ms("2026-08-01"),
            parse_iso("2026-08-01T00:00:00Z").expect("time")
        );
        assert_eq!(
            day_start_ms("2026-02-30"),
            parse_iso("2026-03-02T00:00:00Z").expect("time")
        );
        assert!(is_valid_day("2026-02-30"));
        assert!(!is_valid_day("2026-13-01"));
    }

    #[test]
    fn hourly_windows_are_bounded() {
        assert!(
            hourly_window(
                Some("2026-08-06T04:37:00.000Z"),
                Some("2026-08-07T04:37:00.000Z")
            )
            .is_ok()
        );
        assert!(
            hourly_window(
                Some("2026-08-06T04:37:00.000Z"),
                Some("2026-08-07T04:37:00.001Z")
            )
            .is_err()
        );
        assert!(
            hourly_window(
                Some("2026-08-06T04:37:00.000Z"),
                Some("2026-08-06T04:37:00.000Z")
            )
            .is_err()
        );
        assert!(hourly_window(None, None).is_err());
    }

    #[test]
    fn scans_window_records_and_reports_sources() {
        let dir = tempfile::tempdir().expect("dir");
        let project = dir.path().join("project");
        fs::create_dir(&project).expect("project");
        fs::write(
            project.join("a.jsonl"),
            claude_line(1, "2026-08-01", 5) + &claude_line(2, "2026-09-15", 7),
        )
        .expect("a");
        fs::write(project.join("b.jsonl"), "{\"x\":1}\n").expect("b");
        let root = dir.path().to_str().expect("utf8").to_owned();
        let source = Dir {
            provider: Provider::Claude,
            dir: root.clone(),
            volume_id: "1:2".into(),
        };
        let window = window();
        let cache = FileCache::default();
        let formatter = DayFormatter::new("UTC");
        let scanned = scan_dir(&cache, &source, &window, &formatter);
        let rates = RateTable::default();
        let outcome = aggregate(
            &[scanned],
            &window,
            &Prices {
                rates: &rates,
                overrides: &json!({}),
                aliases: &json!({}),
            },
            "host",
        );
        assert_eq!(outcome.buckets.len(), 1);
        assert_eq!(outcome.buckets[0]["day"], "2026-08-01");
        assert_eq!(outcome.buckets[0]["sourcePath"], root);
        assert_eq!(outcome.buckets[0]["costSource"], "unpriced");
        assert_eq!(outcome.buckets[0]["unpricedTokens"], 15);
        let source = &outcome.sources[0];
        assert_eq!(source["status"], "ok");
        assert_eq!(source["scannedFiles"], 1);
        assert_eq!(source["distinctSessions"], 1);
        assert_eq!(source["message"], Value::Null);
    }

    #[test]
    fn missing_folders_are_reported() {
        let source = Dir {
            provider: Provider::Codex,
            dir: "/nonexistent/sessions".into(),
            volume_id: String::new(),
        };
        let window = window();
        let scanned = scan_dir(
            &FileCache::default(),
            &source,
            &window,
            &DayFormatter::new("UTC"),
        );
        let rates = RateTable::default();
        let outcome = aggregate(
            &[scanned],
            &window,
            &Prices {
                rates: &rates,
                overrides: &json!({}),
                aliases: &json!({}),
            },
            "host",
        );
        assert_eq!(outcome.sources[0]["status"], "missing");
        assert_eq!(
            outcome.sources[0]["message"],
            "No transcript directory on this environment."
        );
    }

    #[test]
    fn sessions_in_two_codex_files_count_once() {
        let rollout = || {
            [
                json!({"type": "session_meta", "timestamp": "2026-08-01T10:00:00Z",
                    "payload": {"type": "session_meta", "id": "s1"}}),
                json!({"type": "turn_context", "timestamp": "2026-08-01T10:00:01Z",
                    "payload": {"type": "turn_context", "model": "gpt-6"}}),
                json!({"type": "event_msg", "timestamp": "2026-08-01T10:00:05Z",
                    "payload": {"type": "token_count", "info": {"last_token_usage": {"input_tokens": 100, "output_tokens": 9}}}}),
            ]
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>()
        };
        let dir = tempfile::tempdir().expect("dir");
        fs::create_dir(dir.path().join("a")).expect("a");
        fs::create_dir(dir.path().join("b")).expect("b");
        fs::write(dir.path().join("a/r.jsonl"), rollout()).expect("a");
        fs::write(dir.path().join("b/r.jsonl"), rollout()).expect("b");
        let source = Dir {
            provider: Provider::Codex,
            dir: dir.path().to_str().expect("utf8").to_owned(),
            volume_id: String::new(),
        };
        let window = window();
        let scanned = scan_dir(
            &FileCache::default(),
            &source,
            &window,
            &DayFormatter::new("UTC"),
        );
        let rates = RateTable::default();
        let outcome = aggregate(
            &[scanned],
            &window,
            &Prices {
                rates: &rates,
                overrides: &json!({}),
                aliases: &json!({}),
            },
            "host",
        );
        assert_eq!(outcome.buckets[0]["records"], 1);
        assert_eq!(outcome.buckets[0]["totals"]["outputTokens"], 9);
    }
}
