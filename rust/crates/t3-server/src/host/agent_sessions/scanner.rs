//! Finds the sessions Claude Code, Codex and Pi left on this machine and the projects they ran
//! in (`AgentSessionScanner.ts`). Everything here blocks: call it off the async threads.

use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde::de::DeserializeSeed;
use serde_json::{Map, Value, json};

use super::git::{self, Identity};
use super::json::{Select, Unread, read_line, read_stream};
use super::transcript::{
    ClaudeFields, ClaudeWindow, Parsed, Record, Source, Thread, codex_history_base, js_trim, parse,
};
use crate::orchestration::locale_compare;
use crate::time::{format_iso, now_iso, now_ms};
use crate::workspace::paths::{basename, expand_home, home_dir, is_absolute, join, resolve};

const MAX_TRANSCRIPTS: usize = 5000;
const MAX_DISCOVERY_OPERATIONS: usize = MAX_TRANSCRIPTS * 4;
const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_METADATA_OPERATIONS: usize = MAX_TRANSCRIPTS * 4;
const MAX_METADATA_RECORDS: usize = 100_000;
const MAX_METADATA_RECORDS_PER_TRANSCRIPT: usize = 1000;
const METADATA_READ_BYTES: usize = 8 * 1024;
const MAX_CWD_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_SESSION_INDEX_BYTES: u64 = 1024 * 1024;
const MAX_PROJECT_ROOT_ROWS: i64 = 100_000;
const RECENT_WINDOW_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const MAX_IMPORT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_HISTORY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IMPORT_TRANSCRIPTS: usize = 100;
const MAX_IMPORT_RECORDS: usize = 100_000;
/// A longer record is read as it arrives instead of being held.
const MAX_HELD_LINE: u64 = 32 * 1024 * 1024;

const COMPRESSED: &str = ".jsonl.zst";

/// The file a transcript was when it was read, so a changed one is read again.
#[derive(Clone, PartialEq)]
pub struct FileIdentity {
    size: u64,
    mtime_ms: Option<i64>,
    device: u64,
    inode: String,
    birthtime_ms: Option<i64>,
}

impl FileIdentity {
    fn of(stats: &Metadata) -> Self {
        let ms = |time: std::io::Result<std::time::SystemTime>| {
            let nanos = match time.ok()?.duration_since(UNIX_EPOCH) {
                Ok(after) => i128::try_from(after.as_nanos()).ok()?,
                Err(before) => -i128::try_from(before.duration().as_nanos()).ok()?,
            };
            // Node's `Date` for a file time is rounded to the millisecond.
            i64::try_from((nanos + 500_000).div_euclid(1_000_000)).ok()
        };
        Self {
            size: stats.len(),
            mtime_ms: ms(stats.modified()),
            device: stats.dev(),
            inode: stats.ino().to_string(),
            birthtime_ms: ms(stats.created()),
        }
    }

    /// Whether a recorded import read this very file at `path`.
    fn is(&self, path: &str, source: &Value) -> bool {
        let inode = match &source["inode"] {
            Value::String(inode) => *inode == self.inode,
            // Older records kept a number, which past 2^53 is not the inode any more.
            Value::Number(inode) => inode.as_u64().is_some_and(|inode| {
                inode <= 9_007_199_254_740_991 && inode.to_string() == self.inode
            }),
            _ => false,
        };
        inode
            && source["filePath"] == path
            && source["size"].as_f64() == Some(self.size as f64)
            && source["mtimeMs"].as_f64() == self.mtime_ms.map(|ms| ms as f64)
            && source["device"].as_f64() == Some(self.device as f64)
            && source["birthtimeMs"].as_f64() == self.birthtime_ms.map(|ms| ms as f64)
    }

    /// `AgentSessionImportSource`.
    fn record(&self, path: &str, source: Source, instance: &str, session: &str) -> Value {
        json!({
            "provider": source.driver(),
            "providerInstanceId": instance,
            "providerSessionId": session,
            "filePath": path,
            "size": self.size,
            "mtimeMs": self.mtime_ms,
            "device": self.device,
            "inode": self.inode,
            "birthtimeMs": self.birthtime_ms,
        })
    }
}

#[derive(Clone)]
struct Transcript {
    path: String,
    mtime_ms: i64,
    instance: String,
    home: String,
    identity: FileIdentity,
    /// The folders of the project Codex keeps the chat in.
    roots: Option<Vec<String>>,
}

/// The transcripts one instance ran in one folder.
struct Candidate {
    cwd: String,
    source: Source,
    instance: String,
    home: String,
    last_active_ms: i64,
    transcripts: Vec<Transcript>,
}

pub struct Collected {
    candidates: Vec<Candidate>,
    truncated: bool,
    metadata_truncated: bool,
}

/// What earlier scans found, and the lock that keeps imports from holding two histories at once.
#[derive(Default)]
pub struct Cache {
    collected: Mutex<Option<Arc<Collected>>>,
    reading: Mutex<()>,
}

/// T3 Code's own folders.
struct OwnDirs {
    base: String,
    worktrees: String,
}

pub struct Scanner<'a> {
    pub settings: Map<String, Value>,
    /// The imported transcripts of every thread: `{cwd, importedTranscripts}`.
    pub runtimes: Vec<Value>,
    pub cache: &'a Cache,
    own: OwnDirs,
    real_own: OwnDirs,
    scratch: HashSet<String>,
    scratch_parents: [String; 2],
}

/// The project a folder counts toward.
#[derive(Clone)]
struct Project {
    key: String,
    path: String,
    git: Option<Value>,
    /// The git folder of the linked worktree the folder is.
    worktree: Option<String>,
}

#[derive(Clone)]
pub struct Worktree {
    pub path: String,
    pub branch: Option<String>,
}

pub enum Outcome {
    Importable {
        source: Source,
        instance: String,
        thread: Box<Thread>,
        record: Value,
        /// The project's linked worktree the session ran in.
        worktree: Option<Worktree>,
    },
    AlreadyImported(Value),
    Duplicate(Value),
    Skipped,
}

fn stat(path: &str) -> Option<Metadata> {
    std::fs::metadata(path).ok()
}

fn real_path(path: &str) -> String {
    std::fs::canonicalize(path)
        .ok()
        .and_then(|real| real.to_str().map(str::to_owned))
        .unwrap_or_else(|| path.to_owned())
}

/// `normalizeProjectPathForComparison`.
pub fn comparable(path: &str) -> String {
    let path = js_trim(path);
    match path.trim_end_matches('/') {
        "" => path.to_owned(),
        trimmed => trimmed.to_owned(),
    }
}

fn is_under(path: &str, folder: &str) -> bool {
    let slashed = |path: &str| format!("{}/", path.replace('\\', "/"));
    slashed(path).starts_with(&slashed(folder))
}

/// The same key for every path that leads to one folder.
fn directory_key(path: &str, known: Option<&Metadata>) -> String {
    let path = resolve(&[path]);
    let read = if known.is_none() { stat(&path) } else { None };
    match known.or(read.as_ref()) {
        Some(stats) if stats.ino() > 0 => format!("inode:{}:{}", stats.dev(), stats.ino()),
        _ => format!("path:{}", comparable(&real_path(&path))),
    }
}

fn list(folder: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn absolute(cwd: &str) -> Option<String> {
    let path = expand_home(js_trim(cwd));
    is_absolute(&path).then(|| resolve(&[&path]))
}

/// Looks through one home at a bounded cost.
struct Discovery<'a> {
    home: &'a str,
    instance: &'a str,
    left: usize,
    truncated: bool,
    found: Vec<Transcript>,
}

impl Discovery<'_> {
    fn spend(&mut self) -> bool {
        if self.left == 0 {
            self.truncated = true;
            return false;
        }
        self.left -= 1;
        true
    }

    fn list(&mut self, folder: &str) -> Vec<String> {
        if self.spend() {
            list(folder)
        } else {
            Vec::new()
        }
    }

    fn add(&mut self, path: String) -> bool {
        if !self.spend() {
            return false;
        }
        if let Some(stats) = stat(&path).filter(Metadata::is_file) {
            let identity = FileIdentity::of(&stats);
            if let Some(mtime_ms) = identity.mtime_ms {
                self.found.push(Transcript {
                    path,
                    mtime_ms,
                    instance: self.instance.to_owned(),
                    home: self.home.to_owned(),
                    identity,
                    roots: None,
                });
            }
        }
        true
    }

    fn exhausted(&mut self) -> bool {
        self.truncated |= self.left == 0;
        self.left == 0
    }

    /// Folder names carry no date, so the newest folders go first: a budget that runs out then
    /// drops the oldest sessions.
    fn claude(&mut self) {
        let projects = join(&[self.home, "projects"]);
        let mut dates = self.left;
        let (mut dated, mut undated) = (Vec::new(), Vec::new());
        for name in self.list(&projects) {
            if dates == 0 {
                undated.push(name);
                continue;
            }
            dates -= 1;
            if let Some(stats) = stat(&join(&[&projects, &name])).filter(Metadata::is_dir) {
                dated.push((FileIdentity::of(&stats).mtime_ms.unwrap_or(0), name));
            }
        }
        dated.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| locale_compare(&a.1, &b.1)));
        for name in dated.into_iter().map(|(_, name)| name).chain(undated) {
            if self.exhausted() {
                break;
            }
            let folder = join(&[&projects, &name]);
            for entry in self.list(&folder) {
                if entry.ends_with(".jsonl") && !self.add(join(&[&folder, &entry])) {
                    break;
                }
            }
        }
    }

    fn codex(&mut self) {
        let sessions = join(&[self.home, "sessions"]);
        self.codex_level(&sessions, 3);
        let roots = codex_project_roots(self.home);
        for transcript in &mut self.found {
            transcript.roots = rollout_id(&transcript.path)
                .and_then(|(thread, _)| roots.get(&thread))
                .cloned();
        }
    }

    /// `sessions/year/month/day/rollout-*`, newest first.
    fn codex_level(&mut self, folder: &str, folders_below: usize) {
        for entry in self.list(folder).into_iter().rev() {
            let path = join(&[folder, &entry]);
            if folders_below > 0 {
                if self.exhausted() {
                    break;
                }
                self.codex_level(&path, folders_below - 1);
            } else if entry.starts_with("rollout-")
                && (entry.ends_with(".jsonl") || entry.ends_with(COMPRESSED))
                && !self.add(path)
            {
                break;
            }
        }
    }

    /// Pi keeps a folder per project, but a session folder of the user's own holds them flat.
    fn pi(&mut self) {
        for entry in self.list(self.home) {
            if self.exhausted() {
                break;
            }
            let path = join(&[self.home, &entry]);
            if entry.ends_with(".jsonl") {
                self.add(path);
                continue;
            }
            for nested in self.list(&path) {
                if nested.ends_with(".jsonl") && !self.add(join(&[&path, &nested])) {
                    break;
                }
            }
        }
    }
}

/// The thread of a rollout, and the rollout itself when a rewind continued the thread in it.
fn rollout_id(path: &str) -> Option<(String, Option<String>)> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        let id = "([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})";
        Regex::new(&format!(r"(?i)-{id}(?:_{id})?\.jsonl(?:\.zst)?$")).expect("rollout name")
    });
    let found = NAME.captures(path)?;
    Some((
        found[1].to_owned(),
        found.get(2).map(|id| id.as_str().to_owned()),
    ))
}

/// Codex records a chat's project only here: moving a chat leaves its rollout's folder as it was.
fn codex_project_roots(home: &str) -> HashMap<String, Vec<String>> {
    let read = || -> rusqlite::Result<HashMap<String, Vec<String>>> {
        let database = rusqlite::Connection::open_with_flags(
            join(&[home, "state_5.sqlite"]),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        database.busy_timeout(std::time::Duration::from_millis(100))?;
        let mut statement = database.prepare(
            "SELECT threads.id, project_roots.path
             FROM threads JOIN project_roots ON project_roots.project_id = threads.project_id
             ORDER BY threads.rowid DESC, project_roots.position LIMIT ?1",
        )?;
        let mut roots: HashMap<String, Vec<String>> = HashMap::new();
        let mut rows = statement.query([MAX_PROJECT_ROOT_ROWS])?;
        while let Some(row) = rows.next()? {
            let text = |at: usize| match row.get_ref(at) {
                Ok(rusqlite::types::ValueRef::Text(text)) => {
                    Some(String::from_utf8_lossy(text).into_owned())
                }
                _ => None,
            };
            if let (Some(id), Some(root)) = (text(0), text(1))
                && !js_trim(&root).is_empty()
            {
                roots.entry(id).or_default().push(root);
            }
        }
        Ok(roots)
    };
    read().unwrap_or_default()
}

/// The names Codex gave its threads; the newest one that is not blank wins.
fn codex_names(home: &str) -> HashMap<String, String> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(join(&[home, "session_index.jsonl"]))?;
        let size = file.metadata()?.len();
        // One byte early, so a newline before the tail keeps its first whole record.
        let start = size.saturating_sub(MAX_SESSION_INDEX_BYTES + 1);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(size - start).read_to_end(&mut bytes)?;
        if start > 0 {
            let first = bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(0, |at| at + 1);
            bytes.drain(..first);
        }
        Ok(bytes)
    };
    let mut names = HashMap::new();
    for line in String::from_utf8_lossy(&read().unwrap_or_default()).split('\n') {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let (Some(id), Some(name)) = (entry["id"].as_str(), entry["thread_name"].as_str())
            && !js_trim(name).is_empty()
        {
            names.insert(id.to_owned(), js_trim(name).to_owned());
        }
    }
    names
}

/// What reading the transcripts' first records may cost.
struct Budget {
    bytes: u64,
    operations: usize,
    records: usize,
    truncated: bool,
}

/// Hands out a transcript a record at a time and pays for each read.
struct CwdReader<'a> {
    file: Box<dyn Read>,
    budget: &'a mut Budget,
    chunk: Vec<u8>,
    at: usize,
    read: u64,
    size: u64,
    end: End,
    started: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum End {
    /// Inside a record.
    Open,
    Newline,
    File,
    /// The budget is spent.
    Spent,
}

impl CwdReader<'_> {
    fn next_byte(&mut self) -> Option<u8> {
        if self.end != End::Open {
            return None;
        }
        if self.at == self.chunk.len() {
            let max = MAX_CWD_SCAN_BYTES.min(self.size);
            if self.read >= max {
                self.end = if self.read < self.size {
                    End::Spent
                } else {
                    End::File
                };
                self.budget.truncated |= self.end == End::Spent;
                return None;
            }
            if self.budget.bytes == 0 || self.budget.operations == 0 {
                self.budget.truncated = true;
                self.end = End::Spent;
                return None;
            }
            let size = (METADATA_READ_BYTES as u64)
                .min(max - self.read)
                .min(self.budget.bytes);
            self.budget.operations -= 1;
            self.budget.bytes -= size;
            self.chunk
                .resize(usize::try_from(size).unwrap_or(METADATA_READ_BYTES), 0);
            let got = self.file.read(&mut self.chunk).unwrap_or(0);
            self.chunk.truncate(got);
            self.at = 0;
            self.read += got as u64;
            if got == 0 {
                self.end = End::File;
                return None;
            }
        }
        let byte = self.chunk[self.at];
        self.at += 1;
        if byte == b'\n' {
            self.end = End::Newline;
            return None;
        }
        self.started = true;
        Some(byte)
    }
}

impl Read for CwdReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        match (out.first_mut(), self.next_byte()) {
            (Some(slot), Some(byte)) => {
                *slot = byte;
                Ok(1)
            }
            _ => Ok(0),
        }
    }
}

/// Only what says where a session ran.
static CWD: Select = Select::Fields(&[
    ("cwd", Select::Leaf),
    ("type", Select::Leaf),
    (
        "payload",
        Select::Fields(&[
            ("cwd", Select::Leaf),
            (
                "source",
                Select::Fields(&[("subagent", Select::Leaf), ("subAgent", Select::Leaf)]),
            ),
        ]),
    ),
]);

/// Stops at a top-level `cwd`: Claude writes it before the message, so a record with a large
/// image need not be read to its end. Pi's small header must be whole before it is trusted.
struct FindCwd<'a> {
    stop: bool,
    found: &'a Cell<Option<String>>,
    rest: &'a mut Map<String, Value>,
}

impl<'de> serde::de::Visitor<'de> for FindCwd<'_> {
    type Value = ();

    fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("a record")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut input: A) -> Result<(), A::Error> {
        while let Some(key) = input.next_key::<String>()? {
            let value = match key.as_str() {
                "cwd" | "type" => input.next_value::<Value>()?,
                "payload" => input.next_value_seed(super::json::fields_of(&CWD, "payload"))?,
                _ => {
                    input.next_value::<serde::de::IgnoredAny>()?;
                    continue;
                }
            };
            if self.stop
                && key == "cwd"
                && let Some(cwd) = value.as_str().filter(|cwd| !js_trim(cwd).is_empty())
            {
                self.found.set(Some(cwd.to_owned()));
                return Err(serde::de::Error::custom("found"));
            }
            self.rest.insert(key, value);
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for FindCwd<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, input: D) -> Result<(), D::Error> {
        input.deserialize_map(self)
    }
}

/// The folder a transcript names first, unless it is one of Codex's subagents.
fn read_cwd(source: Source, transcript: &Transcript, budget: &mut Budget) -> Option<String> {
    if transcript.identity.size == 0 {
        return None;
    }
    if budget.bytes == 0 || budget.operations < 2 || budget.records == 0 {
        budget.truncated = true;
        return None;
    }
    budget.operations -= 1;
    let compressed = transcript.path.ends_with(COMPRESSED);
    let mut reader = CwdReader {
        file: open(&transcript.path, compressed)?.1,
        budget,
        chunk: Vec::new(),
        at: 0,
        read: 0,
        size: if compressed {
            u64::MAX
        } else {
            transcript.identity.size
        },
        end: End::Open,
        started: false,
    };
    let mut records = 0;
    let mut reserve = |budget: &mut Budget| {
        if records == MAX_METADATA_RECORDS_PER_TRANSCRIPT || budget.records == 0 {
            budget.truncated = true;
            return false;
        }
        records += 1;
        budget.records -= 1;
        true
    };
    loop {
        (reader.end, reader.started) = (End::Open, false);
        let found = Cell::new(None);
        let mut record = Map::new();
        let read = {
            let mut input = serde_json::Deserializer::from_reader(&mut reader);
            let find = FindCwd {
                stop: source != Source::Pi,
                found: &found,
                rest: &mut record,
            };
            find.deserialize(&mut input).and_then(|()| input.end())
        };
        if let Some(cwd) = found.into_inner() {
            return reserve(reader.budget).then_some(cwd);
        }
        while reader.next_byte().is_some() {}
        match reader.end {
            End::Spent | End::Open => return None,
            End::File if !reader.started => return None,
            End::File | End::Newline => {
                if !reserve(reader.budget) {
                    return None;
                }
            }
        }
        if source == Source::Pi {
            let cwd = record.get("cwd").and_then(Value::as_str).map(js_trim);
            if let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty())
                && read.is_ok()
                && record.get("type") == Some(&json!("session"))
            {
                return Some(cwd.to_owned());
            }
        } else if read.is_ok()
            && let Some(payload) = record.get("payload")
        {
            let source_of = &payload["source"];
            if source == Source::Codex
                && record.get("type") == Some(&json!("session_meta"))
                && (source_of.get("subagent").is_some() || source_of.get("subAgent").is_some())
            {
                return None;
            }
            if let Some(cwd) = payload["cwd"]
                .as_str()
                .filter(|cwd| !js_trim(cwd).is_empty())
            {
                return Some(cwd.to_owned());
            }
        }
        if reader.end == End::File {
            return None;
        }
    }
}

fn open(path: &str, compressed: bool) -> Option<(File, Box<dyn Read>)> {
    let file = File::open(path).ok()?;
    let input = file.try_clone().ok()?;
    let input: Box<dyn Read> = if compressed {
        Box::new(zstd::stream::read::Decoder::new(input).ok()?)
    } else {
        Box::new(input)
    };
    Some((file, input))
}

struct Snapshot {
    records: Vec<Record>,
    dropped: usize,
    cwd: Option<String>,
    fields: ClaudeFields,
    history_bytes: u64,
}

/// Reads one line at a time, counting bytes, and never holds a very long one.
struct Lines<R> {
    input: BufReader<R>,
    read: u64,
}

struct RestOfLine<'a, R> {
    lines: &'a mut Lines<R>,
    done: bool,
}

impl<R: Read> Read for RestOfLine<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        let held = self.lines.input.fill_buf()?;
        let end = held.iter().position(|byte| *byte == b'\n');
        let size = end.unwrap_or(held.len()).min(out.len());
        out[..size].copy_from_slice(&held[..size]);
        let newline = end == Some(size);
        self.done = newline || held.is_empty();
        let used = size + usize::from(newline);
        self.lines.input.consume(used);
        self.lines.read += used as u64;
        Ok(size)
    }
}

impl<R: Read> Lines<R> {
    /// The next record, or `None` at the end of the file.
    fn next(&mut self, left: &Cell<u64>) -> std::io::Result<Option<Result<Value, Unread>>> {
        let mut line = Vec::new();
        let got = (&mut self.input)
            .take(MAX_HELD_LINE)
            .read_until(b'\n', &mut line)?;
        self.read += got as u64;
        if got == 0 {
            return Ok(None);
        }
        let record = &super::transcript::RECORD;
        if line.last() == Some(&b'\n') {
            line.pop();
        } else if got as u64 == MAX_HELD_LINE {
            let mut rest = RestOfLine {
                lines: self,
                done: false,
            };
            let value = read_stream(line.as_slice().chain(&mut rest), record, left);
            std::io::copy(&mut rest, &mut std::io::sink())?;
            return Ok(Some(value));
        }
        Ok(Some(read_line(&line, record, left)))
    }
}

/// The kept records of a transcript that is still the file `expected` names; `prefix` reads only
/// what a rewound rollout inherited: its length, and the history bytes already held.
fn read_transcript(
    path: &str,
    expected: &FileIdentity,
    source: Source,
    unpacked_left: &mut u64,
    prefix: Option<(u64, u64)>,
) -> Option<Snapshot> {
    let compressed = path.ends_with(COMPRESSED);
    let to_end = compressed && prefix.is_none();
    let limit = match prefix {
        Some((end, _)) => end,
        None if compressed => MAX_IMPORT_BYTES.min(*unpacked_left),
        None => expected.size,
    };
    if (!compressed && limit > expected.size) || limit > MAX_IMPORT_BYTES {
        return None;
    }
    let (file, input) = open(path, compressed)?;
    let unchanged = || {
        let stats = file.metadata().ok()?;
        (FileIdentity::of(&stats) == *expected).then_some(())
    };
    unchanged()?;
    let mut lines = Lines {
        input: BufReader::with_capacity(32 * 1024, input.take(limit)),
        read: 0,
    };
    let mut snapshot = Snapshot {
        records: Vec::new(),
        dropped: 0,
        cwd: None,
        fields: ClaudeFields::default(),
        history_bytes: prefix.map_or(0, |(_, held)| held),
    };
    let mut window = ClaudeWindow::default();
    loop {
        let budget = MAX_HISTORY_BYTES.saturating_sub(snapshot.history_bytes);
        let left = Cell::new(budget);
        let before = lines.read;
        let next = lines.next(&left);
        if compressed {
            *unpacked_left = unpacked_left.saturating_sub(lines.read - before);
        }
        let Some(value) = next.ok()? else {
            break;
        };
        let value = match value {
            Ok(value) => value,
            Err(Unread::Limit) => return None,
            Err(Unread::Malformed) => continue,
        };
        let bytes = budget - left.get();
        if source == Source::Pi && snapshot.cwd.is_none() && value["type"] == "session" {
            snapshot.cwd = value["cwd"]
                .as_str()
                .map(|cwd| js_trim(cwd).to_owned())
                .filter(|cwd| !cwd.is_empty());
        }
        let Some(mut record) = Record::decode(&value) else {
            if source == Source::Pi {
                snapshot.records.extend(Record::decode_pi_links(&value));
            }
            continue;
        };
        if source != Source::Pi && snapshot.cwd.is_none() {
            snapshot.cwd = record.cwd().map(str::to_owned);
        }
        if source == Source::Claude {
            snapshot.fields.fold(&record);
        }
        if !record.is_retained(source) {
            continue;
        }
        if source == Source::Claude {
            let released = window.push(record, bytes);
            snapshot.history_bytes += bytes;
            snapshot.history_bytes -= released;
        } else if source == Source::Pi && record.is_pi_side_message() {
            record.message = None;
            snapshot.records.push(record);
        } else {
            snapshot.records.push(record);
            snapshot.history_bytes += bytes;
        }
        if snapshot.records.len() > MAX_IMPORT_RECORDS {
            return None;
        }
    }
    if lines.read < limit && !to_end {
        return None;
    }
    // A full rollout that fills the budget is only usable if it ends here.
    if to_end && lines.read == limit {
        let mut rest = lines.input.into_inner();
        rest.set_limit(1);
        if rest.read(&mut [0]).ok()? > 0 {
            return None;
        }
    }
    unchanged()?;
    if source == Source::Claude {
        snapshot.dropped = window.dropped;
        snapshot.records = window.records();
    }
    Some(snapshot)
}

/// The newest transcripts, taken from each instance in turn.
fn select(transcripts: Vec<Transcript>) -> Vec<Transcript> {
    let mut queues: Vec<(String, std::collections::VecDeque<Transcript>)> = Vec::new();
    for transcript in transcripts {
        match queues.iter_mut().find(|(id, _)| *id == transcript.instance) {
            Some((_, queue)) => queue.push_back(transcript),
            None => queues.push((transcript.instance.clone(), [transcript].into())),
        }
    }
    let mut selected = Vec::new();
    while selected.len() < MAX_TRANSCRIPTS && queues.iter().any(|(_, queue)| !queue.is_empty()) {
        for (_, queue) in &mut queues {
            if selected.len() < MAX_TRANSCRIPTS {
                selected.extend(queue.pop_front());
            }
        }
    }
    selected
}

fn instance_environment(variables: Option<&Value>, name: &str) -> String {
    variables
        .and_then(Value::as_array)
        .and_then(|list| list.iter().rev().find(|variable| variable["name"] == name))
        .and_then(|variable| variable["value"].as_str().map(str::to_owned))
        .or_else(|| std::env::var(name).ok())
        .unwrap_or_default()
}

/// Where an instance keeps its sessions; `None` when its stored settings do not decode.
fn instance_home(source: Source, instance: &Value) -> Option<String> {
    let environment = instance.get("environment");
    let configured = |key: &str| match instance.get("config") {
        None => Some(String::new()),
        Some(config) if !config.is_object() => None,
        Some(config) => match config.get(key) {
            None => Some(String::new()),
            Some(Value::String(text)) => Some(js_trim(text).to_owned()),
            Some(_) => None,
        },
    };
    let or_default = |path: &str, folder: &str| {
        if js_trim(path).is_empty() {
            join(&[&home_dir(), folder])
        } else {
            resolve(&[&expand_home(js_trim(path))])
        }
    };
    match source {
        Source::Pi => {
            let instance = super::super::usage::sources::Instance {
                id: String::new(),
                config: None,
                environment: super::super::usage::sources::merged_environment(environment),
            };
            Some(super::super::usage::sources::pi_sessions_dir(&instance))
        }
        Source::Claude => {
            let mut home = configured("homePath")?;
            if home.is_empty() {
                home = instance_environment(environment, "CLAUDE_CONFIG_DIR");
            }
            Some(or_default(&home, ".claude"))
        }
        Source::Codex => {
            let mut home = configured("homePath")?;
            if home.is_empty() && configured("shadowHomePath")?.is_empty() {
                home = instance_environment(environment, "CODEX_HOME");
            }
            Some(or_default(&home, ".codex"))
        }
    }
}

impl<'a> Scanner<'a> {
    pub fn new(
        config: &crate::config::ServerConfig,
        worktrees: String,
        settings: Map<String, Value>,
        runtimes: Vec<Value>,
        cache: &'a Cache,
    ) -> Self {
        let home = home_dir();
        let own = OwnDirs {
            base: resolve(&[&config.base_dir.to_string_lossy()]),
            worktrees: resolve(&[&worktrees]),
        };
        let real_own = OwnDirs {
            base: real_path(&own.base),
            worktrees: real_path(&own.worktrees),
        };
        // `/private/tmp` is what macOS reports for sessions started in `/tmp`.
        let temporary = std::env::temp_dir();
        let scratch = [&home, &*temporary.to_string_lossy(), "/tmp", "/private/tmp"]
            .into_iter()
            .map(|path| comparable(&resolve(&[path])))
            .collect();
        Self {
            settings,
            runtimes,
            cache,
            own,
            real_own,
            scratch,
            scratch_parents: [
                join(&[&home, "Downloads"]),
                join(&[&home, "Documents", "Codex"]),
            ],
        }
    }

    fn is_scratch(&self, path: &str) -> bool {
        self.scratch.contains(&comparable(path))
            || self
                .scratch_parents
                .iter()
                .any(|parent| is_under(path, parent))
    }

    fn is_own(path: &str, own: &OwnDirs) -> bool {
        is_under(path, &own.base)
            || is_under(path, &own.worktrees)
            || format!("{}/", path.replace('\\', "/")).contains("/.t3/worktrees/")
    }

    fn is_excluded(&self, path: &str, own: &OwnDirs) -> bool {
        self.is_scratch(path) || Self::is_own(path, own)
    }

    /// A folder that may be offered as a project; a link can hide one that may not.
    fn project_directory(&self, path: &str) -> Option<Metadata> {
        if self.is_excluded(path, &self.own) {
            return None;
        }
        let stats = stat(path).filter(Metadata::is_dir)?;
        (!self.is_excluded(&real_path(path), &self.real_own)).then_some(stats)
    }

    /// The project each folder counts toward: a linked worktree counts toward its main checkout.
    fn projects_of(&self, folders: Vec<String>) -> HashMap<String, Option<Project>> {
        let mut stats: HashMap<String, Option<Metadata>> = HashMap::new();
        for folder in folders {
            if let Entry::Vacant(slot) = stats.entry(folder) {
                let found = self.project_directory(slot.key());
                slot.insert(found);
            }
        }
        let known: Vec<String> = stats
            .iter()
            .filter(|(_, stats)| stats.is_some())
            .map(|(folder, _)| folder.clone())
            .collect();
        let mut identities = git::identities(&known);
        stats
            .into_iter()
            .map(|(folder, stats)| {
                let project = match (stats, identities.remove(&folder)) {
                    (Some(_), Some(Identity::Worktree { git_dir, main, git })) => {
                        main.and_then(|main| {
                            let stats = self.project_directory(&main)?;
                            Some(Project {
                                key: directory_key(&main, Some(&stats)),
                                path: main,
                                git,
                                worktree: Some(git_dir),
                            })
                        })
                    }
                    (Some(stats), Some(identity)) => Some(Project {
                        key: directory_key(&folder, Some(&stats)),
                        path: folder.clone(),
                        git: match identity {
                            Identity::Repository(git) => Some(git),
                            _ => None,
                        },
                        worktree: None,
                    }),
                    _ => None,
                };
                (folder, project)
            })
            .collect()
    }

    /// Only a chat left in a scratch folder, such as Codex's own, takes its project's root.
    fn project_cwd(&self, cwd: String, roots: Option<&Vec<String>>) -> String {
        let Some(root) = roots.and_then(|roots| roots.first()) else {
            return cwd;
        };
        let folder = resolve(&[&expand_home(js_trim(&cwd))]);
        if !self.is_scratch(&folder)
            || Self::is_own(&folder, &self.own)
            || Self::is_own(&real_path(&folder), &self.real_own)
        {
            return cwd;
        }
        root.clone()
    }

    /// The homes of a source's enabled instances, the default instance first and none twice.
    fn homes(&self, source: Source) -> Vec<(String, String)> {
        let driver = source.driver();
        let empty = Map::new();
        let configured = self
            .settings
            .get("providerInstances")
            .and_then(Value::as_object);
        let configured = configured.unwrap_or(&empty);
        let mut instances: Vec<(String, Value)> = configured
            .iter()
            .filter(|(_, instance)| instance["driver"] == driver)
            .map(|(id, instance)| (id.clone(), instance.clone()))
            .collect();
        if !configured.contains_key(driver) {
            instances.push((driver.to_owned(), json!({})));
        }
        instances.retain(|(_, instance)| {
            super::super::usage::sources::instance_enabled(
                driver,
                instance.get("enabled").and_then(Value::as_bool),
                instance.get("config"),
            )
        });
        instances.sort_by_key(|(id, _)| id != driver);
        let mut seen = HashSet::new();
        instances
            .into_iter()
            .filter_map(|(id, instance)| Some((instance_home(source, &instance)?, id)))
            .filter(|(home, _)| seen.insert(directory_key(home, None)))
            .collect()
    }

    /// Every transcript of a source. Homes share the budget; what small ones leave goes to those
    /// that ran out, which look again with it.
    fn discover(&self, source: Source, truncated: &mut bool) -> Vec<Transcript> {
        let homes = self.homes(source);
        let look = |(home, instance): &(String, String), budget: usize| {
            let mut discovery = Discovery {
                home,
                instance,
                left: budget,
                truncated: budget == 0,
                found: Vec::new(),
            };
            if budget > 0 {
                match source {
                    Source::Claude => discovery.claude(),
                    Source::Codex => discovery.codex(),
                    Source::Pi => discovery.pi(),
                }
            }
            (
                discovery.found,
                discovery.truncated,
                budget - discovery.left,
            )
        };
        let count = homes.len().max(1);
        let mut found: Vec<_> = homes
            .iter()
            .enumerate()
            .map(|(index, home)| {
                let extra = usize::from(index < MAX_DISCOVERY_OPERATIONS % count);
                look(home, MAX_DISCOVERY_OPERATIONS / count + extra)
            })
            .collect();
        let used: usize = found.iter().map(|(.., used)| used).sum();
        let mut unused = MAX_DISCOVERY_OPERATIONS.saturating_sub(used);
        let short = |found: &[(Vec<Transcript>, bool, usize)]| -> Vec<usize> {
            (0..found.len()).filter(|index| found[*index].1).collect()
        };
        let mut starved = short(&found);
        while unused > 0 && !starved.is_empty() {
            for (position, index) in starved.iter().enumerate() {
                if unused == 0 {
                    break;
                }
                let before = found[*index].2;
                let extra = unused.div_ceil(starved.len() - position);
                found[*index] = look(&homes[*index], before + extra);
                unused = unused.saturating_sub(found[*index].2.saturating_sub(before));
            }
            starved = short(&found);
        }
        *truncated |= !starved.is_empty();
        found
            .into_iter()
            .flat_map(|(transcripts, ..)| transcripts)
            .collect()
    }

    fn collect(&self) -> Collected {
        // An unchanged imported transcript keeps the folder of its import, so it costs no read.
        // Codex is left out: its first record also marks the subagents that must stay hidden.
        let mut imported: HashMap<(&str, &str), Vec<(&str, &Value)>> = HashMap::new();
        for runtime in &self.runtimes {
            let Some(cwd) = runtime["cwd"].as_str() else {
                continue;
            };
            for source in runtime["importedTranscripts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let key = (
                    source["providerInstanceId"].as_str().unwrap_or_default(),
                    source["filePath"].as_str().unwrap_or_default(),
                );
                imported.entry(key).or_default().push((cwd, source));
            }
        }
        let mut out = Collected {
            candidates: Vec::new(),
            truncated: false,
            metadata_truncated: false,
        };
        for source in Source::ALL {
            let mut transcripts = self.discover(source, &mut out.truncated);
            transcripts.sort_by(|a, b| {
                b.mtime_ms
                    .cmp(&a.mtime_ms)
                    .then_with(|| locale_compare(&a.path, &b.path))
            });
            out.truncated |= transcripts.len() > MAX_TRANSCRIPTS;
            let mut budget = Budget {
                bytes: MAX_METADATA_BYTES,
                operations: MAX_METADATA_OPERATIONS,
                records: MAX_METADATA_RECORDS,
                truncated: false,
            };
            let mut groups: Vec<Candidate> = Vec::new();
            let mut by_folder: HashMap<(String, String), usize> = HashMap::new();
            for transcript in select(transcripts) {
                let known = imported
                    .get(&(transcript.instance.as_str(), transcript.path.as_str()))
                    .filter(|_| source != Source::Codex)
                    .and_then(|imports| {
                        imports.iter().find(|(_, import)| {
                            import["provider"] == source.driver()
                                && transcript.identity.is(&transcript.path, import)
                        })
                    });
                let cwd = match known {
                    Some((cwd, _)) => Some((*cwd).to_owned()),
                    None => read_cwd(source, &transcript, &mut budget),
                };
                let Some(cwd) = cwd else {
                    continue;
                };
                let cwd = self.project_cwd(cwd, transcript.roots.as_ref());
                let at = *by_folder
                    .entry((transcript.instance.clone(), cwd.clone()))
                    .or_insert_with(|| {
                        groups.push(Candidate {
                            cwd,
                            source,
                            instance: transcript.instance.clone(),
                            home: transcript.home.clone(),
                            last_active_ms: transcript.mtime_ms,
                            transcripts: Vec::new(),
                        });
                        groups.len() - 1
                    });
                groups[at].last_active_ms = groups[at].last_active_ms.max(transcript.mtime_ms);
                groups[at].transcripts.push(transcript);
            }
            out.candidates.extend(groups);
            out.metadata_truncated |= budget.truncated;
        }
        out.truncated |= out.metadata_truncated;
        out
    }

    fn collected(&self) -> std::sync::MutexGuard<'_, Option<Arc<Collected>>> {
        self.cache
            .collected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `AgentSessionScanResult`; `projects` are the environment's own, as `(id, folder)`.
    pub fn scan(&self, projects: &[(String, String)]) -> Value {
        struct Merged<'a> {
            project: &'a Project,
            sources: Vec<&'static str>,
            threads: usize,
            last_active_ms: i64,
        }
        let collected = Arc::new(self.collect());
        *self.collected() = Some(collected.clone());
        let folders = collected
            .candidates
            .iter()
            .filter_map(|c| absolute(&c.cwd))
            .collect();
        let directories = self.projects_of(folders);
        let mut merged: Vec<Merged<'_>> = Vec::new();
        for candidate in &collected.candidates {
            let Some(project) =
                absolute(&candidate.cwd).and_then(|folder| directories.get(&folder)?.as_ref())
            else {
                continue;
            };
            let driver = candidate.source.driver();
            match merged
                .iter_mut()
                .find(|entry| entry.project.key == project.key)
            {
                Some(entry) => {
                    if !entry.sources.contains(&driver) {
                        entry.sources.push(driver);
                    }
                    entry.threads += candidate.transcripts.len();
                    entry.last_active_ms = entry.last_active_ms.max(candidate.last_active_ms);
                }
                None => merged.push(Merged {
                    project,
                    sources: vec![driver],
                    threads: candidate.transcripts.len(),
                    last_active_ms: candidate.last_active_ms,
                }),
            }
        }
        // Projects are matched by their real folder too: a transcript may name another link to it.
        let mut by_root: HashMap<String, &(String, String)> = HashMap::new();
        for project in projects {
            let root = resolve(&[&expand_home(&project.1)]);
            by_root.insert(comparable(&root), project);
            by_root.insert(directory_key(&root, None), project);
        }
        let mut candidates: Vec<(i64, String, Value)> = merged
            .into_iter()
            .map(|entry| {
                let known = by_root
                    .get(&comparable(&entry.project.path))
                    .or_else(|| by_root.get(&entry.project.key));
                let path = known.map_or(&entry.project.path, |(_, root)| root);
                let name = basename(path);
                let mut out = json!({
                    "path": path,
                    "title": if name.is_empty() { path } else { &name },
                });
                if let Some((id, _)) = known {
                    out["projectId"] = json!(id);
                }
                out["sources"] = json!(entry.sources);
                out["threadCount"] = json!(entry.threads);
                out["lastActiveAt"] = json!(format_iso(entry.last_active_ms));
                out["alreadyImported"] = json!(known.is_some());
                out["git"] = json!(entry.project.git);
                (entry.last_active_ms, path.clone(), out)
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| locale_compare(&a.1, &b.1)));
        let candidates: Vec<Value> = candidates.into_iter().map(|(.., out)| out).collect();
        let mut out = json!({"candidates": candidates, "scannedAt": now_iso()});
        if collected.truncated {
            out["truncated"] = json!(true);
        }
        out
    }

    /// The last thirty days of sessions of the project at `workspace_root`, newest first;
    /// `completed` are the transcripts its threads already hold.
    pub fn recent(&self, workspace_root: &str, completed: Vec<Value>) -> Option<Recent<'_>> {
        let root = resolve(&[&expand_home(workspace_root)]);
        if self.is_excluded(&root, &self.own) || self.is_excluded(&real_path(&root), &self.real_own)
        {
            return None;
        }
        let root_key = directory_key(&root, None);
        let now = now_ms();
        let cached = self.collected().clone();
        // Imports made since a scan that ran out of budget can free some for what it cut off.
        let collected = cached
            .filter(|cached| !cached.metadata_truncated)
            .unwrap_or_else(|| {
                let fresh = Arc::new(self.collect());
                *self.collected() = Some(fresh.clone());
                fresh
            });
        let folders = collected
            .candidates
            .iter()
            .filter_map(|c| absolute(&c.cwd))
            .collect();
        let directories = self.projects_of(folders);
        let mut recent = Recent {
            scanner: self,
            root_key,
            directories,
            worktrees: HashMap::new(),
            queue: Vec::new(),
            completed,
            imported: HashSet::new(),
            names: HashMap::new(),
            bytes_left: MAX_IMPORT_BYTES,
            unpacked_left: MAX_IMPORT_BYTES,
            transcripts_left: MAX_IMPORT_TRANSCRIPTS,
            rollouts: HashMap::new(),
            archived: HashMap::new(),
            collected: collected.clone(),
        };
        for (index, candidate) in collected.candidates.iter().enumerate() {
            let Some(folder) = absolute(&candidate.cwd) else {
                continue;
            };
            if recent.belongs(&folder) {
                recent.queue.extend(
                    candidate
                        .transcripts
                        .iter()
                        .filter(|t| t.mtime_ms >= now - RECENT_WINDOW_MS && t.mtime_ms <= now)
                        .map(|transcript| (index, transcript.clone())),
                );
            }
        }
        // Taken from the end.
        recent.queue.sort_by(|(_, a), (_, b)| {
            a.mtime_ms
                .cmp(&b.mtime_ms)
                .then_with(|| locale_compare(&b.path, &a.path))
        });
        Some(recent)
    }
}

pub struct Recent<'a> {
    scanner: &'a Scanner<'a>,
    root_key: String,
    directories: HashMap<String, Option<Project>>,
    worktrees: HashMap<String, Option<Worktree>>,
    queue: Vec<(usize, Transcript)>,
    completed: Vec<Value>,
    /// `(instance, session)` pairs already met; the newest transcript of a session wins.
    imported: HashSet<(String, String)>,
    names: HashMap<String, HashMap<String, String>>,
    bytes_left: u64,
    unpacked_left: u64,
    transcripts_left: usize,
    rollouts: HashMap<String, HashMap<String, String>>,
    archived: HashMap<String, HashMap<String, String>>,
    collected: Arc<Collected>,
}

fn index_rollouts<'p>(paths: impl Iterator<Item = &'p String>) -> HashMap<String, String> {
    paths
        .filter_map(|path| {
            let (thread, rollout) = rollout_id(path)?;
            Some((rollout.unwrap_or(thread), path.clone()))
        })
        .collect()
}

impl Recent<'_> {
    /// A linked worktree's sessions count toward its main checkout, so they come with it.
    fn belongs(&mut self, folder: &str) -> bool {
        if directory_key(folder, None) == self.root_key {
            return true;
        }
        if !self.directories.contains_key(folder) {
            let found = self.scanner.projects_of(vec![folder.to_owned()]);
            self.directories.extend(found);
        }
        self.directories
            .get(folder)
            .and_then(Option::as_ref)
            .is_some_and(|project| project.key == self.root_key)
    }

    fn worktree(&mut self, folder: &str) -> Option<Worktree> {
        if let Some(known) = self.worktrees.get(folder) {
            return known.clone();
        }
        let project = self.directories.get(folder).and_then(Option::as_ref);
        let worktree = project
            .and_then(|project| project.worktree.as_ref())
            .filter(|_| directory_key(folder, None) != self.root_key)
            .map(|git_dir| Worktree {
                path: folder.to_owned(),
                branch: git::worktree_branch(folder, git_dir),
            });
        self.worktrees.insert(folder.to_owned(), worktree.clone());
        worktree
    }

    /// A history base may have been archived; an archived rollout is read, never imported.
    fn rollout_path(&mut self, instance: &str, home: &str, id: &str) -> Option<String> {
        let collected = self.collected.clone();
        let live = self.rollouts.entry(instance.to_owned()).or_insert_with(|| {
            let mine = collected
                .candidates
                .iter()
                .filter(|c| c.source == Source::Codex && c.instance == instance);
            index_rollouts(mine.flat_map(|c| c.transcripts.iter().map(|t| &t.path)))
        });
        if let Some(path) = live.get(id) {
            return Some(path.clone());
        }
        let archived = self.archived.entry(home.to_owned()).or_insert_with(|| {
            let folder = join(&[home, "archived_sessions"]);
            let paths: Vec<String> = list(&folder)
                .iter()
                .filter(|name| name.starts_with("rollout-"))
                .map(|name| join(&[&folder, name]))
                .collect();
            index_rollouts(paths.iter())
        });
        archived.get(id).cloned()
    }

    /// The prefixes a rewound rollout inherits, oldest first. Without all of them the rollout is
    /// imported on its own.
    fn inherited(
        &mut self,
        instance: &str,
        home: &str,
        records: &[Record],
        mut history_bytes: u64,
    ) -> Option<Vec<Record>> {
        let mut prefixes: Vec<Vec<Record>> = Vec::new();
        let mut visited = HashSet::new();
        let mut base = codex_history_base(records);
        while let Some((thread, end)) = base {
            if !visited.insert(thread.clone()) {
                return None;
            }
            let path = self.rollout_path(instance, home, &thread)?;
            let compressed = path.ends_with(COMPRESSED);
            if end
                > if compressed {
                    self.unpacked_left
                } else {
                    self.bytes_left
                }
            {
                return None;
            }
            let stats = stat(&path).filter(Metadata::is_file)?;
            if !compressed {
                self.bytes_left -= end;
            }
            let read = read_transcript(
                &path,
                &FileIdentity::of(&stats),
                Source::Codex,
                &mut self.unpacked_left,
                Some((end, history_bytes)),
            )?;
            history_bytes = read.history_bytes;
            base = codex_history_base(&read.records);
            // The rollout's own header names the thread; an inherited one may name a fork's parent.
            let kept = read
                .records
                .into_iter()
                .filter(|record| !record.is_session_meta());
            prefixes.push(kept.collect());
        }
        Some(prefixes.into_iter().rev().flatten().collect())
    }

    pub fn next(&mut self) -> Option<Outcome> {
        loop {
            let (index, transcript) = self.queue.pop()?;
            let cache = self.scanner.cache;
            let _reading = cache
                .reading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(outcome) = self.read(index, &transcript) {
                return Some(outcome);
            }
        }
    }

    fn read(&mut self, index: usize, transcript: &Transcript) -> Option<Outcome> {
        let collected = self.collected.clone();
        let candidate = &collected.candidates[index];
        let (source, instance) = (candidate.source, candidate.instance.as_str());
        let path = transcript.path.as_str();
        let recorded = |import: &&Value| {
            import["providerInstanceId"] == instance && import["filePath"] == path
        };
        let known = self.completed.iter().any(|import| recorded(&import));
        if !known && (self.transcripts_left == 0 || self.bytes_left == 0) {
            return Some(Outcome::Skipped);
        }
        let Some(stats) = stat(path).filter(Metadata::is_file) else {
            return Some(Outcome::Skipped);
        };
        let identity = FileIdentity::of(&stats);
        let done = self
            .completed
            .iter()
            .filter(recorded)
            .find(|import| import["provider"] == source.driver() && identity.is(path, import));
        if let Some(done) = done {
            let session = done["providerSessionId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            return self
                .imported
                .insert((instance.to_owned(), session))
                .then(|| Outcome::AlreadyImported(done.clone()));
        }
        let compressed = path.ends_with(COMPRESSED);
        if self.transcripts_left == 0
            || identity.size > self.bytes_left
            || (compressed && self.unpacked_left == 0)
        {
            return Some(Outcome::Skipped);
        }
        self.bytes_left -= identity.size;
        let read = read_transcript(path, &identity, source, &mut self.unpacked_left, None);
        let Some((snapshot, cwd)) =
            read.and_then(|mut read| Some((read.cwd.take()?, read)).map(|(c, r)| (r, c)))
        else {
            return Some(Outcome::Skipped);
        };
        let cwd = self.scanner.project_cwd(cwd, transcript.roots.as_ref());
        let Some(folder) = absolute(&cwd).filter(|folder| self.belongs(folder)) else {
            return Some(Outcome::Skipped);
        };
        let worktree = self.worktree(&folder);
        let own = snapshot.records;
        let inherited = (source == Source::Codex)
            .then(|| self.inherited(instance, &candidate.home, &own, snapshot.history_bytes))
            .flatten();
        let whole = inherited.is_some();
        let records: Vec<Record> = inherited.into_iter().flatten().chain(own).collect();
        let name = basename(path);
        let name = name
            .strip_suffix(if compressed { COMPRESSED } else { ".jsonl" })
            .unwrap_or(&name);
        let at = transcript.mtime_ms;
        let mut thread = match parse(
            source,
            name,
            at,
            &records,
            &snapshot.fields,
            snapshot.dropped,
        ) {
            Parsed::Thread(thread) => thread,
            // A history base that could not be read may hold the conversation.
            Parsed::Empty if source != Source::Codex || whole => return None,
            Parsed::Empty | Parsed::Unusable => return Some(Outcome::Skipped),
        };
        // A transcript that cannot be used costs bytes but no slot: it is never recorded, so it
        // would keep older sessions out on every try.
        self.transcripts_left -= 1;
        if source == Source::Codex {
            let home = &candidate.home;
            let names = self
                .names
                .entry(home.clone())
                .or_insert_with(|| codex_names(home));
            if let Some(name) = names.get(&thread.session_id) {
                thread.title.clone_from(name);
            }
        }
        let record = identity.record(path, source, instance, &thread.session_id);
        if !self
            .imported
            .insert((instance.to_owned(), thread.session_id.clone()))
        {
            return Some(Outcome::Duplicate(record));
        }
        Some(Outcome::Importable {
            source,
            instance: instance.to_owned(),
            thread,
            record,
            worktree,
        })
    }
}
