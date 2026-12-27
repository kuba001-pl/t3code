//! OpenCode's own databases, and the message files of its older versions
//! (`provider-opencode/src/server/usage.ts`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use regex::Regex;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::Value;

use super::claude::token_count;
use super::reader::{Interner, Parsed};
use super::record::{Provider, Record, Speed, Totals};
use super::sources::Instance;
use crate::workspace::paths::{expand_home, home_dir, is_absolute, join, resolve};

const UNREADABLE: &str = "Some OpenCode history could not be read.";
/// Providers whose bare model ids the rate table holds under a prefix of its own.
const RATE_PREFIXES: [(&str, &str); 1] = [("opencode-go", "opencode_go")];

/// What a row says besides its document.
#[derive(Default)]
struct Row<'a> {
    id: &'a str,
    session: &'a str,
    created: Option<f64>,
}

fn parse_message(source: &str, row: &Row, strings: &mut Interner) -> Option<Record> {
    let message: Value = serde_json::from_str(source).ok()?;
    if message.get("role").is_some_and(|role| role != "assistant") {
        return None;
    }
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let either = |first: String, second: &Value| {
        if first.is_empty() {
            text(second)
        } else {
            first
        }
    };
    let (usage, model_reference) = (&message["tokens"], &message["model"]);
    let model = either(text(&model_reference["id"]), &model_reference["modelID"]);
    let model = either(model, &message["modelID"]);
    let provider = either(text(&model_reference["providerID"]), &message["providerID"]);
    let created = match &message["time"]["created"] {
        Value::Null => row.created?,
        created => created.as_f64()?,
    };
    if model.is_empty() {
        return None;
    }
    let reasoning = token_count(usage.get("reasoning"));
    let totals = Totals {
        uncached_input: token_count(usage.get("input")),
        cached_input: token_count(usage["cache"].get("read")),
        cache_creation: token_count(usage["cache"].get("write")),
        output: token_count(usage.get("output")) + reasoning,
        reasoning,
    };
    if totals.is_empty() {
        return None;
    }
    let id = either(row.id.to_owned(), &message["id"]);
    // Zero stands for unknown rates and paid plans alike; only OpenCode's free models cost nothing.
    let is_free =
        matches!(provider.as_str(), "opencode" | "opencode-go") && model.ends_with("-free");
    let rate_model = RATE_PREFIXES
        .iter()
        .find(|(name, _)| *name == provider && !model.contains('/'))
        .map(|(_, prefix)| strings.intern(&format!("{prefix}/{model}")));
    Some(Record {
        provider: Provider::OpenCode,
        timestamp_ms: created as i64,
        model: strings.intern(&model),
        rate_model,
        session_id: strings.intern(&either(row.session.to_owned(), &message["sessionID"])),
        totals,
        cache_creation_1h: 0,
        reported_cost_usd: message["cost"]
            .as_f64()
            .filter(|cost| *cost > 0.0 || (is_free && *cost == 0.0)),
        speed: Speed::Standard,
        model_calls: None,
        unresolved_tier_turn: None,
        dedupe_key: (!id.is_empty()).then(|| format!("opencode:{id}").into()),
    })
}

/// Sessions forked from another one: the parent, the last message copied from it, and when.
type Forks = HashMap<String, (String, i64, f64)>;

fn columns(connection: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    connection
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get(1))?
        .collect()
}

fn forks(connection: &Connection) -> rusqlite::Result<Forks> {
    connection
        .prepare(
            "SELECT fork.id, fork.fork_session_id, fork.time_created,
               (SELECT MAX(copied.seq) FROM session_message AS copied
                WHERE copied.session_id = fork.fork_session_id
                  AND CASE json_extract(fork.fork_boundary, '$.type')
                    WHEN 'through' THEN copied.seq <= boundary.seq
                    WHEN 'before' THEN copied.seq < boundary.seq
                  END)
             FROM session_v2 AS fork
             JOIN session_message AS boundary
               ON boundary.session_id = fork.fork_session_id
              AND boundary.id = json_extract(fork.fork_boundary, '$.messageID')
             WHERE fork.fork_session_id IS NOT NULL AND json_valid(fork.fork_boundary)",
        )?
        .query_map([], |row| {
            let created: Option<f64> = row.get(2)?;
            let last: Option<i64> = row.get(3)?;
            Ok(match (created, last) {
                (Some(created), Some(last)) => Some((row.get(0)?, (row.get(1)?, last, created))),
                _ => None,
            })
        })?
        .filter_map(Result::transpose)
        .collect()
}

/// A fork's copy names the message it was made from, as session and place.
fn original(forks: &Forks, session: &str, seq: i64, created: f64) -> String {
    let (mut session, mut visited) = (session, HashSet::new());
    while let Some((parent, last, at)) = forks.get(session)
        && seq <= *last
        && created < *at
        && visited.insert(session)
    {
        session = parent;
    }
    format!("{session}:{seq}")
}

/// The records of a database since a time, or `None` for one without message tables.
fn read_database(path: &Path, since_ms: i64) -> rusqlite::Result<Option<Vec<Record>>> {
    let mut connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // A writer's lock must not hold the answer up.
    connection.busy_timeout(Duration::from_millis(100))?;
    let connection = connection.transaction()?;
    let tables: HashSet<String> = connection
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let has = |table: &str| tables.contains(table);
    if !has("message") && !has("session_message") {
        return Ok(None);
    }
    let copies = has("session_v2")
        && has("session_message")
        && columns(&connection, "session_message")?.contains("seq")
        && columns(&connection, "session_v2")?.contains("fork_boundary");
    let forks = if copies {
        forks(&connection)?
    } else {
        Forks::new()
    };
    let mut strings = Interner::default();
    let mut originals = HashSet::new();
    let mut records = Vec::new();
    for table in ["message", "session_message"] {
        if !has(table) {
            continue;
        }
        let columns = columns(&connection, table)?;
        let created = if columns.contains("time_created") {
            "time_created"
        } else {
            "NULL"
        };
        let seq = if table == "session_message" && !forks.is_empty() && columns.contains("seq") {
            "seq"
        } else {
            "NULL"
        };
        let mut wanted = vec![
            "CASE WHEN typeof(data) = 'text' AND json_valid(data)
               THEN json_type(data, '$.role') IS NULL OR data ->> '$.role' = 'assistant' END",
            "(?1 IS NULL OR 1)",
        ];
        if table == "session_message" {
            // The request that compacts a session is on its compaction message.
            wanted.push("type IN ('assistant', 'compaction')");
        }
        if created != "NULL" {
            wanted.push("time_created >= ?1");
        }
        // Only the fields that count leave SQLite: a reply's text can be megabytes.
        let mut statement = connection.prepare(&format!(
            "SELECT id, session_id, {created}, {seq}, json_object(
               'tokens', data -> '$.tokens', 'cost', data -> '$.cost', 'model', data -> '$.model',
               'modelID', data -> '$.modelID', 'providerID', data -> '$.providerID',
               'time', data -> '$.time', 'id', data -> '$.id', 'sessionID', data -> '$.sessionID')
             FROM {table} WHERE {} ORDER BY rowid",
            wanted.join(" AND ")
        ))?;
        let mut rows = statement.query(params![since_ms])?;
        while let Some(row) = rows.next()? {
            let text = |at: usize| row.get::<_, String>(at).unwrap_or_default();
            let (id, session, source) = (text(0), text(1), text(4));
            let from = Row {
                id: &id,
                session: &session,
                created: row.get(2).unwrap_or(None),
            };
            let Some(record) = parse_message(&source, &from, &mut strings) else {
                continue;
            };
            if let Ok(Some(seq)) = row.get::<_, Option<i64>>(3) {
                let at = record.timestamp_ms as f64;
                if !originals.insert(original(&forks, &record.session_id, seq, at)) {
                    continue;
                }
            }
            if record.timestamp_ms >= since_ms {
                records.push(record);
            }
        }
    }
    Ok(Some(records))
}

struct Snapshot {
    stamp: String,
    since_ms: i64,
    records: Option<Vec<Record>>,
}

/// What an unchanged database gave last, by path.
static SNAPSHOTS: LazyLock<Mutex<HashMap<PathBuf, Arc<Snapshot>>>> =
    LazyLock::new(Default::default);

fn stamp(path: &Path) -> String {
    let of = |path: &Path| {
        fs::metadata(path).map_or_else(
            |_| "none".to_owned(),
            |info| {
                format!(
                    "{}:{}:{}:{}.{}:{}.{}",
                    info.dev(),
                    info.ino(),
                    info.size(),
                    info.mtime(),
                    info.mtime_nsec(),
                    info.ctime(),
                    info.ctime_nsec()
                )
            },
        )
    };
    let mut log = path.as_os_str().to_owned();
    log.push("-wal");
    format!("{}/{}", of(path), of(Path::new(&log)))
}

fn database(path: &Path, since_ms: i64) -> rusqlite::Result<Arc<Snapshot>> {
    let snapshots = || SNAPSHOTS.lock().unwrap_or_else(PoisonError::into_inner);
    // Taken first, so a write during the read makes the next one read again.
    let stamp = stamp(path);
    if let Some(held) = snapshots().get(path)
        && held.stamp == stamp
        && held.since_ms <= since_ms
    {
        return Ok(held.clone());
    }
    let snapshot = Arc::new(Snapshot {
        records: read_database(path, since_ms)?,
        stamp,
        since_ms,
    });
    snapshots().insert(path.to_owned(), snapshot.clone());
    Ok(snapshot)
}

pub struct Scan {
    pub files: Option<Vec<Parsed>>,
    pub message: Option<String>,
}

struct Reading {
    since_ms: i64,
    seen: HashSet<Arc<str>>,
    files: Vec<Parsed>,
    found: bool,
    failed: bool,
}

impl Reading {
    fn add(&mut self, records: impl IntoIterator<Item = Record>) {
        let mut kept = Vec::new();
        for record in records {
            if record.timestamp_ms >= self.since_ms
                && record
                    .dedupe_key
                    .as_ref()
                    .is_none_or(|key| self.seen.insert(key.clone()))
            {
                kept.push(record);
            }
        }
        self.files.push(Parsed {
            records: kept,
            tail_records: Vec::new(),
            malformed: Vec::new(),
        });
    }

    fn note(&mut self, error: &std::io::Error) {
        self.failed |= error.kind() != ErrorKind::NotFound;
    }

    fn databases(&mut self, root: &Path) {
        static NAME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^opencode(?:-[a-zA-Z0-9_-]+)?\.db$").expect("valid pattern")
        });
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) => return self.note(&error),
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| NAME.is_match(name))
            .collect();
        names.sort_by_key(|name| (name != "opencode.db", name.clone()));
        for name in names {
            self.found = true;
            match database(&root.join(name), self.since_ms) {
                Ok(snapshot) => {
                    self.failed |= snapshot.records.is_none();
                    self.add(snapshot.records.iter().flatten().cloned());
                }
                Err(_) => {
                    self.failed = true;
                    self.add([]);
                }
            }
        }
    }

    /// One JSON file per message, in a folder per session.
    fn message_files(&mut self, directory: &Path) {
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => return self.note(&error),
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                self.message_files(&path);
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json").filter(|_| kind.is_file()) else {
                continue;
            };
            self.found = true;
            // A message is never younger than its file.
            let is_old = entry.metadata().is_ok_and(|info| {
                info.mtime() * 1_000 + info.mtime_nsec() / 1_000_000 < self.since_ms
            });
            if is_old || self.seen.contains(format!("opencode:{id}").as_str()) {
                continue;
            }
            match fs::read_to_string(&path) {
                Ok(source) => {
                    let row = Row {
                        id,
                        ..Row::default()
                    };
                    self.add(parse_message(&source, &row, &mut Interner::default()));
                }
                Err(error) => self.note(&error),
            }
        }
    }
}

pub fn scan(root: &str, since_ms: i64) -> Scan {
    let root = Path::new(root);
    let mut reading = Reading {
        since_ms,
        seen: HashSet::new(),
        files: Vec::new(),
        found: false,
        failed: false,
    };
    reading.databases(root);
    reading.message_files(&root.join("storage").join("message"));
    Scan {
        files: (reading.found || reading.failed).then_some(reading.files),
        message: reading.failed.then(|| UNREADABLE.to_owned()),
    }
}

/// `resolveOpenCodeDataDirs`.
pub fn data_dirs(instance: &Instance) -> Vec<String> {
    let env = |name: &str| instance.environment.get(name).map(|value| value.trim());
    let named: Vec<&str> = env("OPENCODE_DATA_DIR")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|root| !root.is_empty())
        .collect();
    if !named.is_empty() {
        return named
            .into_iter()
            .map(|root| resolve(&[&expand_home(root)]))
            .collect();
    }
    let data = env("XDG_DATA_HOME")
        .filter(|data| is_absolute(data))
        .map_or_else(|| join(&[&home_dir(), ".local", "share"]), str::to_owned);
    vec![resolve(&[&data, "opencode"])]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_forks_copies_count_once() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("opencode.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
                 CREATE TABLE session_v2 (id TEXT, fork_session_id TEXT, fork_boundary TEXT, time_created INTEGER);
                 INSERT INTO session_v2 VALUES ('fork', 'main', '{\"type\":\"through\",\"messageID\":\"m2\"}', 500);",
            )
            .unwrap();
        let add = |id: &str, session: &str, seq: i64, created: i64, cost: f64| {
            let data = json!({"tokens": {"input": 1, "output": 2, "reasoning": 3}, "cost": cost,
                "model": {"id": "kimi", "providerID": "opencode-go"}, "text": "long"});
            writer
                .execute(
                    "INSERT INTO session_message VALUES (?1, ?2, 'assistant', ?3, ?4, ?5)",
                    params![id, session, seq, created, data.to_string()],
                )
                .unwrap();
        };
        add("m1", "main", 1, 100, 0.0);
        add("m2", "main", 2, 200, 0.5);
        add("f1", "fork", 1, 100, 0.0);
        add("f2", "fork", 2, 200, 0.5);
        add("f3", "fork", 3, 600, 0.0);
        let scan = scan(folder.path().to_str().unwrap(), 0);
        assert_eq!(scan.message, None);
        let records = &scan.files.unwrap()[0].records;
        let keys: Vec<&str> = records
            .iter()
            .filter_map(|record| record.dedupe_key.as_deref())
            .collect();
        assert_eq!(keys, ["opencode:m1", "opencode:m2", "opencode:f3"]);
        assert_eq!(records[0].rate_model.as_deref(), Some("opencode_go/kimi"));
        assert_eq!(records[0].totals.output, 5);
        assert_eq!(records[0].reported_cost_usd, None);
        assert_eq!(records[1].reported_cost_usd, Some(0.5));
    }
}
