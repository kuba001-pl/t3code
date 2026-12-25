//! `TerminalManager` (`apps/server/src/terminal/Manager.ts`): PTY sessions keyed by thread and
//! terminal id, numbered events, bounded history persisted under `logs/terminals`, subprocess
//! activity labels, and the metadata stream. Output is read on a blocking thread in 64 KiB
//! reads and coalesced into one event per 10 ms burst, so streaming costs one frame per burst,
//! not per byte.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};

use super::history::{self, History};
use crate::workspace::paths;

pub const DEFAULT_TERMINAL_ID: &str = "term-1";
const DEFAULT_OPEN_COLS: u16 = 120;
const DEFAULT_OPEN_ROWS: u16 = 30;
const OUTPUT_WINDOW: Duration = Duration::from_millis(10);
const PERSIST_DEBOUNCE: Duration = Duration::from_millis(250);
const MAX_OUTPUT_DELTA_ENTRIES: usize = 4_096;
const MAX_TERMINAL_LABEL_LENGTH: usize = 128;
const MAX_HISTORY_FILENAME_BYTES: usize = 143;
const KILL_GRACE: Duration = Duration::from_secs(1);
const ENV_BLOCKLIST: [&str; 10] = [
    "PORT",
    "ELECTRON_RENDERER_PORT",
    "ELECTRON_RUN_AS_NODE",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "WINDOW",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
];
const INTERACTIVE_SHELL_NAMES: [&str; 10] = [
    "bash", "zsh", "fish", "sh", "dash", "ksh", "mksh", "tcsh", "csh", "nu",
];

/// A terminal failure as the wire `TerminalError` union encodes it.
#[derive(Debug)]
pub enum TerminalError {
    Lookup {
        thread_id: String,
        terminal_id: String,
    },
    NotRunning {
        thread_id: String,
        terminal_id: String,
    },
    ProcessChanged,
    CwdNotFound(String),
    CwdNotDirectory(String),
    Write {
        thread_id: String,
        terminal_id: String,
        pid: u32,
        cause: String,
    },
    Spawn(String),
}

impl TerminalError {
    pub fn to_wire(&self) -> Value {
        match self {
            Self::Lookup {
                thread_id,
                terminal_id,
            } => {
                json!({"_tag": "TerminalSessionLookupError", "threadId": thread_id, "terminalId": terminal_id})
            }
            Self::NotRunning {
                thread_id,
                terminal_id,
            } => {
                json!({"_tag": "TerminalNotRunningError", "threadId": thread_id, "terminalId": terminal_id})
            }
            Self::ProcessChanged => json!({"_tag": "TerminalProcessChangedError"}),
            Self::CwdNotFound(cwd) => json!({"_tag": "TerminalCwdNotFoundError", "cwd": cwd}),
            Self::CwdNotDirectory(cwd) => {
                json!({"_tag": "TerminalCwdNotDirectoryError", "cwd": cwd})
            }
            Self::Write {
                thread_id,
                terminal_id,
                pid,
                cause,
            } => json!({
                "_tag": "TerminalWriteError", "threadId": thread_id, "terminalId": terminal_id,
                "terminalPid": pid, "cause": {"name": "Error", "message": cause},
            }),
            Self::Spawn(message) => {
                json!({"_tag": "TerminalSessionLookupError", "threadId": "", "terminalId": "", "message": message})
            }
        }
    }
}

struct State {
    cwd: String,
    worktree_path: Option<String>,
    status: &'static str,
    pid: Option<u32>,
    history: History,
    pending_sequence: String,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
    running_subprocess: bool,
    child_label: Option<String>,
    updated_at: String,
    sequence: u64,
    generation: String,
    cols: u16,
    rows: u16,
    writer: Option<Box<dyn Write + Send>>,
    master: Option<Box<dyn MasterPty + Send>>,
    killer: Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>,
    /// Set once the shell is reaped: its pid may then belong to another process.
    reaped: Arc<AtomicBool>,
    deltas: VecDeque<(u64, String)>,
    delta_base: u64,
    startup_error: Option<String>,
    persist_scheduled: bool,
    /// What the history file holds, so a debounced write only appends new output.
    persisted: Option<history::Cursor>,
    closed: bool,
    shell: String,
    env: Vec<(String, String)>,
    /// Settling the thread closes this terminal, whatever it runs.
    stop_on_settle: bool,
    input_count: u64,
}

pub struct Session {
    thread_id: String,
    terminal_id: String,
    state: Mutex<State>,
    events: broadcast::Sender<Value>,
    /// Held across a history file write so a late debounced append never lands after the
    /// close's full write or `deleteHistory`.
    file: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn terminal_number(terminal_id: &str) -> Option<String> {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)^term(?:inal)?-(\d+)(?:-[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12})?$",
            )
            .expect("valid")
        })
        .captures(terminal_id)
        .map(|c| c[1].to_owned())
}

/// `getTerminalLabel`.
pub fn terminal_label(terminal_id: &str) -> String {
    terminal_number(terminal_id).map_or_else(|| terminal_id.to_owned(), |n| format!("Terminal {n}"))
}

fn truncate_label(value: &str) -> String {
    let units: Vec<u16> = value.encode_utf16().collect();
    if units.len() <= MAX_TERMINAL_LABEL_LENGTH {
        return value.to_owned();
    }
    String::from_utf16_lossy(&units[..MAX_TERMINAL_LABEL_LENGTH])
        .trim_end_matches('\u{FFFD}')
        .to_owned()
}

impl State {
    fn label(&self, terminal_id: &str) -> String {
        match (&self.child_label, self.running_subprocess) {
            (Some(label), true) if !label.trim().is_empty() => truncate_label(label.trim()),
            _ => truncate_label(&terminal_label(terminal_id)),
        }
    }

    fn advance(&mut self) -> u64 {
        self.sequence += 1;
        self.updated_at = crate::time::now_iso();
        self.sequence
    }

    /// `terminalActivityMark`.
    fn activity_mark(&self) -> u64 {
        self.sequence + self.input_count
    }

    fn set_stop_on_settle(&mut self, input: &Value) {
        if let Some(stop) = input["stopOnSettle"].as_bool() {
            self.stop_on_settle = stop;
        }
    }
}

impl Session {
    fn snapshot_locked(&self, state: &State) -> Value {
        let mut history_text = state.history.value();
        history_text.push_str(&state.pending_sequence);
        let mut snapshot = json!({
            "threadId": self.thread_id,
            "terminalId": self.terminal_id,
            "cwd": state.cwd,
            "worktreePath": state.worktree_path,
            "status": state.status,
            "pid": state.pid,
            "supportsConditionalWrites": true,
            "history": history_text,
            "exitCode": state.exit_code,
            "exitSignal": state.exit_signal,
            "label": state.label(&self.terminal_id),
            "updatedAt": state.updated_at,
            "sequence": state.sequence,
            "sessionGeneration": state.generation,
            "cols": state.cols,
            "rows": state.rows,
        });
        if let Some(error) = &state.startup_error {
            snapshot["error"] = json!(error);
        }
        snapshot
    }

    /// `snapshotForAttach`: only the output after `afterSequence` when the client still holds
    /// this generation's earlier output.
    fn snapshot_for_attach(&self, state: &State, input: &Value) -> Value {
        let after = input["afterSequence"].as_u64();
        let generation = input["sessionGeneration"].as_str();
        let max_bytes = input["maxHistoryBytes"].as_u64().map(|b| b as usize);
        let delta = match (after, generation) {
            (Some(after), Some(generation))
                if generation == state.generation
                    && after >= state.delta_base
                    && after <= state.sequence
                    && state.pending_sequence.is_empty() =>
            {
                let mut text = String::new();
                let mut ok = true;
                for (sequence, data) in &state.deltas {
                    if *sequence > after {
                        text.push_str(data);
                        if max_bytes.is_some_and(|m| text.len() > m) {
                            ok = false;
                            break;
                        }
                    }
                }
                ok.then_some(text)
            }
            _ => None,
        };
        let mut snapshot = self.snapshot_locked(state);
        if let Some(delta) = delta {
            snapshot["history"] = json!(delta);
            snapshot["incremental"] = json!(true);
        }
        snapshot
    }

    fn summary_locked(&self, state: &State) -> Value {
        json!({
            "threadId": self.thread_id,
            "terminalId": self.terminal_id,
            "cwd": state.cwd,
            "worktreePath": state.worktree_path,
            "status": state.status,
            "pid": state.pid,
            "exitCode": state.exit_code,
            "exitSignal": state.exit_signal,
            "hasRunningSubprocess": state.running_subprocess,
            "label": state.label(&self.terminal_id),
            "updatedAt": state.updated_at,
        })
    }

    fn event(&self, kind: &str, sequence: u64, extra: Value) -> Value {
        let mut event = json!({"threadId": self.thread_id, "terminalId": self.terminal_id, "sequence": sequence, "type": kind});
        if let (Some(target), Some(source)) = (event.as_object_mut(), extra.as_object()) {
            for (k, v) in source {
                target.insert(k.clone(), v.clone());
            }
        }
        event
    }
}

pub struct Manager {
    id: String,
    sessions: Mutex<HashMap<(String, String), Arc<Session>>>,
    metadata: broadcast::Sender<Value>,
    generations: AtomicU64,
    logs_dir: Mutex<Option<PathBuf>>,
    poller: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// The process-wide terminal manager.
pub fn get() -> &'static Arc<Manager> {
    static MANAGER: OnceLock<Arc<Manager>> = OnceLock::new();
    MANAGER.get_or_init(|| {
        Arc::new(Manager {
            id: uuid::Uuid::new_v4().to_string(),
            sessions: Mutex::default(),
            metadata: broadcast::channel(256).0,
            generations: AtomicU64::new(1),
            logs_dir: Mutex::default(),
            poller: Mutex::default(),
        })
    })
}

fn base64url(text: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text.as_bytes())
}

fn hash_id(id: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(id.as_bytes()))
}

/// `legacySafeThreadId`: each UTF-16 unit outside `[a-zA-Z0-9._-]` becomes `_`.
fn legacy_safe_thread_id(thread_id: &str) -> String {
    thread_id
        .chars()
        .flat_map(|c| {
            let kept = c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
            let units = if kept { 1 } else { c.len_utf16() };
            std::iter::repeat_n(if kept { c } else { '_' }, units)
        })
        .collect()
}

/// `hasLegacyHistoryName`: a legacy name inside the `terminal_` namespace would alias another
/// thread's history (case-insensitively on some filesystems), so such threads have none.
fn legacy_history_name(thread_id: &str) -> Option<String> {
    let safe = legacy_safe_thread_id(thread_id);
    (!safe.to_lowercase().starts_with("terminal_")).then(|| format!("{safe}.log"))
}

fn history_file_name(thread_part: String, terminal_part: Option<String>) -> String {
    match terminal_part {
        None => format!("{thread_part}.log"),
        Some(terminal) => format!("{thread_part}_{terminal}.log"),
    }
}

/// `normalizedRuntimeEnv`: the variables a caller launches the shell with, in one order.
fn runtime_env(input: &Value) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = input["env"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect();
    env.sort_unstable();
    env
}

fn shell_args(shell: &str) -> Vec<String> {
    if paths::basename(shell).to_lowercase() == "zsh" {
        vec!["-o".into(), "nopromptsp".into()]
    } else {
        Vec::new()
    }
}

fn is_excluded_env(key: &str) -> bool {
    let upper = key.to_uppercase();
    upper.starts_with("T3CODE_")
        || upper.starts_with("VITE_")
        || ENV_BLOCKLIST.contains(&upper.as_str())
}

/// One process table read from `/proc`: parent links and command names.
struct ProcessTable {
    children: HashMap<u32, Vec<u32>>,
    command: HashMap<u32, String>,
}

impl ProcessTable {
    /// `pid` and everything below it.
    fn descendants(&self, pid: u32) -> Vec<u32> {
        let mut found = vec![pid];
        let mut next = 0;
        while let Some(parent) = found.get(next).copied() {
            next += 1;
            for child in self.children.get(&parent).into_iter().flatten() {
                if !found.contains(child) {
                    found.push(*child);
                }
            }
        }
        found
    }
}

/// Tells the local server scanner which processes a terminal runs. Called with the session's
/// state locked, so a poll cannot register a terminal that has just closed.
fn register_processes(session: &Session, processes: Vec<u32>) {
    crate::host::local_servers::register_terminal(
        &session.thread_id,
        &session.terminal_id,
        processes,
    );
}

fn read_process_table() -> ProcessTable {
    let mut table = ProcessTable {
        children: HashMap::new(),
        command: HashMap::new(),
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return table;
    };
    for entry in entries.filter_map(Result::ok) {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        let comm = stat[open + 1..close].to_owned();
        let ppid = stat[close + 2..]
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        table.command.insert(pid, comm);
        table.children.entry(ppid).or_default().push(pid);
    }
    for children in table.children.values_mut() {
        children.sort_unstable();
    }
    table
}

/// The process table read off the runtime; `None` when `/proc` cannot be read.
async fn process_table() -> Option<ProcessTable> {
    tokio::task::spawn_blocking(read_process_table)
        .await
        .ok()
        .filter(|table| !table.command.is_empty())
}

fn foreground_group(pid: u32) -> Option<i64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat[close + 2..].split(' ').nth(5)?.parse().ok()
}

/// `deriveSubprocessInspectResult`: whether the shell runs a command, and its name.
fn inspect_subprocess(table: &ProcessTable, pid: u32, shell: &str) -> (bool, Option<String>) {
    let name = |p: u32| {
        table
            .command
            .get(&p)
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty())
    };
    let shell_name = name(pid);
    let root_is_command = shell_name.as_ref().is_some_and(|n| {
        *n != paths::basename(shell)
            && !INTERACTIVE_SHELL_NAMES.contains(&n.trim_start_matches('-'))
    });
    let fg = foreground_group(pid);
    let child = if root_is_command {
        Some(pid)
    } else {
        table.children.get(&pid).and_then(|children| {
            children.iter().copied().find(|c| {
                shell_name.is_none()
                    || name(*c) != shell_name
                    || table.children.get(c).is_some_and(|g| !g.is_empty())
                    || fg.is_some_and(|g| g != i64::from(pid))
            })
        })
    };
    match child {
        None => (false, None),
        Some(child) => (true, name(child).map(|n| truncate_label(&n))),
    }
}

impl Manager {
    /// A thread's running terminals, with each one's shell process.
    fn running(&self, thread_id: &str) -> Vec<(Arc<Session>, u32)> {
        lock(&self.sessions)
            .values()
            .filter(|session| session.thread_id == thread_id)
            .filter_map(|session| {
                let state = lock(&session.state);
                let pid = state.pid.filter(|_| state.status == "running")?;
                Some((session.clone(), pid))
            })
            .collect()
    }

    /// `hasActiveSubprocess`: a thread's terminal still runs a program, which keeps the thread
    /// from settling. Settling closes `stopOnSettle` terminals, so their work does not count.
    pub async fn has_active_subprocess(&self, thread_id: &str) -> bool {
        let mut running = self.running(thread_id);
        running.retain(|(session, _)| !lock(&session.state).stop_on_settle);
        if running.is_empty() {
            return false;
        }
        let table = process_table().await;
        running.iter().any(|(session, pid)| {
            let state = lock(&session.state);
            match &table {
                Some(table) => inspect_subprocess(table, *pid, &state.shell).0,
                None => state.running_subprocess,
            }
        })
    }

    /// `closeIdle`: closes the thread's terminals (or the one) that run nothing. It inspects now,
    /// so a command started after the last poll still protects its terminal.
    pub async fn close_idle(self: &Arc<Self>, thread_id: &str, terminal_id: Option<&str>) {
        let mut running = self.running(thread_id);
        running.retain(|(session, _)| terminal_id.is_none_or(|id| id == session.terminal_id));
        if running.is_empty() {
            return;
        }
        let marks: Vec<u64> = running
            .iter()
            .map(|(session, _)| lock(&session.state).activity_mark())
            .collect();
        let Some(table) = process_table().await else {
            eprintln!("terminal: failed to close idle terminals: no process list");
            return;
        };
        for ((session, pid), mark) in running.iter().zip(marks) {
            let busy = {
                let state = lock(&session.state);
                inspect_subprocess(&table, *pid, &state.shell).0 || state.activity_mark() != mark
            };
            if !busy {
                self.close(&json!({"threadId": thread_id, "terminalId": session.terminal_id}))
                    .await;
            }
        }
    }

    /// `closeOnSettle`.
    pub async fn close_on_settle(self: &Arc<Self>, thread_id: &str) {
        let stopped: Vec<String> = lock(&self.sessions)
            .values()
            .filter(|session| session.thread_id == thread_id && lock(&session.state).stop_on_settle)
            .map(|session| session.terminal_id.clone())
            .collect();
        for terminal_id in stopped {
            self.close(&json!({"threadId": thread_id, "terminalId": terminal_id}))
                .await;
        }
        self.close_idle(thread_id, None).await;
    }

    /// A running terminal's shell and its process (`getShell`).
    pub fn shell(&self, thread_id: &str, terminal_id: &str) -> Option<(String, u32)> {
        let session = self.session(thread_id, terminal_id)?;
        let state = lock(&session.state);
        let pid = state.pid.filter(|_| state.status == "running")?;
        Some((state.shell.clone(), pid))
    }

    pub fn set_logs_dir(&self, dir: PathBuf) {
        let mut logs = lock(&self.logs_dir);
        if logs.is_none() {
            let _ = std::fs::create_dir_all(&dir);
            *logs = Some(dir);
        }
    }

    fn encoded_history_name(thread_id: &str, terminal_id: &str) -> String {
        history_file_name(
            format!("terminal_{}", base64url(thread_id)),
            (terminal_id != DEFAULT_TERMINAL_ID).then(|| base64url(terminal_id)),
        )
    }

    fn history_path(&self, thread_id: &str, terminal_id: &str) -> Option<PathBuf> {
        let dir = lock(&self.logs_dir).clone()?;
        let encoded = Self::encoded_history_name(thread_id, terminal_id);
        if encoded.len() <= MAX_HISTORY_FILENAME_BYTES {
            return Some(dir.join(encoded));
        }
        Some(dir.join(history_file_name(
            format!("terminal_sha256.{}", hash_id(thread_id)),
            (terminal_id != DEFAULT_TERMINAL_ID).then(|| hash_id(terminal_id)),
        )))
    }

    /// `historyPaths`: the current name first, then the names older versions wrote.
    fn history_paths(&self, thread_id: &str, terminal_id: &str) -> Vec<PathBuf> {
        let Some(dir) = lock(&self.logs_dir).clone() else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        let candidates = [
            self.history_path(thread_id, terminal_id),
            Some(dir.join(Self::encoded_history_name(thread_id, terminal_id))),
            (terminal_id == DEFAULT_TERMINAL_ID)
                .then(|| legacy_history_name(thread_id).map(|name| dir.join(name)))
                .flatten(),
        ];
        for path in candidates.into_iter().flatten() {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths
    }

    /// `readHistory`: the first history found; one under an older name moves to the current
    /// name, capped like a live history.
    fn read_history(&self, thread_id: &str, terminal_id: &str) -> String {
        let Some(next) = self.history_path(thread_id, terminal_id) else {
            return String::new();
        };
        for source in self.history_paths(thread_id, terminal_id) {
            let Ok(bytes) = std::fs::read(&source) else {
                continue;
            };
            let raw = history::read_tail(&bytes);
            if source == next {
                return raw;
            }
            let capped = History::new(&raw).value();
            let temporary = next.with_file_name(format!(".history-{}", uuid::Uuid::new_v4()));
            let migrated = std::fs::write(&temporary, &capped)
                .and_then(|()| std::fs::rename(&temporary, &next));
            if let Err(error) = migrated {
                let _ = std::fs::remove_file(&temporary);
                eprintln!(
                    "terminal: failed to migrate history {}: {error}",
                    source.display()
                );
            } else if let Err(error) = std::fs::remove_file(&source) {
                eprintln!("terminal: failed to remove legacy terminal history: {error}");
            }
            return capped;
        }
        String::new()
    }

    /// `deleteHistory`: every name this terminal's history may have.
    fn delete_history(&self, thread_id: &str, terminal_id: &str) {
        for path in self.history_paths(thread_id, terminal_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// `deleteAllHistoryForThread`: every terminal's history of the thread, legacy name included.
    fn delete_all_history_for_thread(&self, thread_id: &str) {
        let Some(dir) = lock(&self.logs_dir).clone() else {
            return;
        };
        let parts = [
            format!("terminal_{}", base64url(thread_id)),
            format!("terminal_sha256.{}", hash_id(thread_id)),
        ];
        let legacy = legacy_history_name(thread_id);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let matches = legacy.as_deref() == Some(name.as_str())
                || parts.iter().any(|part| {
                    name == format!("{part}.log") || name.starts_with(&format!("{part}_"))
                });
            if matches {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn schedule_persist(self: &Arc<Self>, session: &Arc<Session>) {
        {
            let mut state = lock(&session.state);
            if state.persist_scheduled || state.closed {
                return;
            }
            state.persist_scheduled = true;
        }
        let this = self.clone();
        let session = session.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PERSIST_DEBOUNCE).await;
            let _ = tokio::task::spawn_blocking(move || this.persist(&session, false)).await;
        });
    }

    /// Writes the history file: only the new output after a debounce (`persistenceUpdate`), the
    /// whole history when `immediate`. Blocking file IO.
    fn persist(&self, session: &Session, immediate: bool) {
        let _file = lock(&session.file);
        let update = {
            let mut state = lock(&session.state);
            state.persist_scheduled = false;
            // A closed terminal's history was written (or deleted) when it closed.
            if state.closed && !immediate {
                return;
            }
            let previous = if immediate { None } else { state.persisted };
            let update = state.history.persistence_update(previous);
            if update.append && update.data.is_empty() {
                return;
            }
            // A failed append may have written part of its data: the next write replaces the file.
            state.persisted = None;
            update
        };
        let Some(path) = self.history_path(&session.thread_id, &session.terminal_id) else {
            return;
        };
        let written = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(update.append)
            .truncate(!update.append)
            .open(path)
            .and_then(|mut file| file.write_all(update.data.as_bytes()));
        if written.is_ok() {
            lock(&session.state).persisted = Some(update.cursor);
        }
    }

    fn session(&self, thread_id: &str, terminal_id: &str) -> Option<Arc<Session>> {
        lock(&self.sessions)
            .get(&(thread_id.to_owned(), terminal_id.to_owned()))
            .cloned()
    }

    fn publish(&self, session: &Session, event: Value, metadata: bool) {
        let _ = session.events.send(event);
        if metadata {
            let summary = session.summary_locked(&lock(&session.state));
            let _ = self
                .metadata
                .send(json!({"type": "upsert", "terminal": summary}));
        }
    }

    fn assert_cwd(cwd: &str) -> Result<(), TerminalError> {
        match std::fs::metadata(cwd) {
            Ok(meta) if meta.is_dir() => Ok(()),
            Ok(_) => Err(TerminalError::CwdNotDirectory(cwd.to_owned())),
            Err(_) => Err(TerminalError::CwdNotFound(cwd.to_owned())),
        }
    }

    fn spawn_env(input: &Value, thread_id: &str) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| !is_excluded_env(k))
            .collect();
        let set = |env: &mut Vec<(String, String)>, key: &str, value: String| {
            env.retain(|(k, _)| k != key);
            env.push((key.to_owned(), value));
        };
        set(&mut env, "TERM_PROGRAM", "t3code".into());
        set(&mut env, "TERM_PROGRAM_VERSION", crate::VERSION.into());
        let unset = input["unsetEnv"].as_array().into_iter().flatten();
        for name in unset.filter_map(Value::as_str) {
            env.retain(|(key, _)| key != name);
        }
        for (key, value) in runtime_env(input) {
            set(&mut env, &key, value);
        }
        set(&mut env, "T3CODE_THREAD_ID", thread_id.to_owned());
        if !env.iter().any(|(k, _)| k == "COLORTERM") {
            set(&mut env, "COLORTERM", "truecolor".into());
        }
        let fish = env
            .iter()
            .find(|(k, _)| k == "fish_features")
            .map(|(_, v)| v.clone());
        match fish {
            Some(v) if v.contains("query-term") => {}
            Some(v) => set(&mut env, "fish_features", format!("{v},no-query-term")),
            None => set(&mut env, "fish_features", "no-query-term".into()),
        }
        set(&mut env, "TERM", "xterm-256color".into());
        env
    }

    /// Starts the PTY for `session` (status, pid and readers set on success).
    fn start(
        self: &Arc<Self>,
        session: &Arc<Session>,
        input: &Value,
        terminal_shell: Option<String>,
    ) -> Result<(), TerminalError> {
        let (cwd, cols, rows) = {
            let state = lock(&session.state);
            (state.cwd.clone(), state.cols, state.rows)
        };
        let env = Self::spawn_env(input, &session.thread_id);
        let mut candidates: Vec<String> = Vec::new();
        for candidate in [
            terminal_shell,
            std::env::var("SHELL").ok(),
            Some("/bin/zsh".into()),
            Some("/bin/bash".into()),
            Some("/bin/sh".into()),
        ]
        .into_iter()
        .flatten()
        {
            if !candidate.trim().is_empty() && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| TerminalError::Spawn(e.to_string()))?;
        let mut spawned = None;
        let mut used_shell = String::new();
        for shell in &candidates {
            if !std::path::Path::new(shell).exists() {
                continue;
            }
            let args: Vec<String> = shell_args(shell).into_iter().map(Into::into).collect();
            let launch = crate::agent_scope::wrap_terminal(shell, &args);
            let mut command = CommandBuilder::new(&launch.command);
            command.args(&launch.args);
            command.cwd(&cwd);
            command.env_clear();
            for (key, value) in &env {
                command.env(key, value);
            }
            if let Ok(child) = pair.slave.spawn_command(command) {
                spawned = Some(child);
                used_shell = shell.clone();
                break;
            }
        }
        let Some(mut child) = spawned else {
            return Err(TerminalError::Spawn(format!(
                "No shell could be started (tried {}).",
                candidates.join(", ")
            )));
        };
        drop(pair.slave);
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| TerminalError::Spawn(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| TerminalError::Spawn(e.to_string()))?;
        let pid = child.process_id();
        let killer = child.clone_killer();
        let reaped = Arc::new(AtomicBool::new(false));
        {
            let mut state = lock(&session.state);
            state.status = "running";
            state.pid = pid;
            state.reaped = reaped.clone();
            state.exit_code = None;
            state.exit_signal = None;
            state.writer = Some(writer);
            state.master = Some(pair.master);
            state.killer = Some(killer);
            state.shell = used_shell;
            state.running_subprocess = false;
            state.child_label = None;
            state.startup_error = None;
            state.updated_at = crate::time::now_iso();
        }
        // Reader thread: 64 KiB reads into the coalescing pump.
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("t3-pty-read".into())
            .spawn(move || {
                let mut reader = reader;
                let mut buffer = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(buffer[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(|e| TerminalError::Spawn(e.to_string()))?;
        let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<(Option<i32>, Option<i32>)>();
        std::thread::Builder::new()
            .name("t3-pty-wait".into())
            .spawn(move || {
                let status = child.wait();
                reaped.store(true, Ordering::SeqCst);
                let result = match status {
                    Ok(status) => {
                        let code = status.exit_code() as i32;
                        match status.signal() {
                            Some(_) => (None, Some(signal_number(&status))),
                            None => (Some(code), None),
                        }
                    }
                    Err(_) => (None, None),
                };
                let _ = exit_tx.send(result);
            })
            .map_err(|e| TerminalError::Spawn(e.to_string()))?;
        let this = self.clone();
        let pumped = session.clone();
        tokio::spawn(async move { this.pump(pumped, rx, exit_rx, pid).await });
        lock(&session.state).cwd = cwd;
        self.ensure_poller();
        Ok(())
    }

    /// Coalesces PTY output (10 ms after an emission), decodes UTF-8 across reads, numbers each
    /// event, appends history, then reports the exit once output has drained.
    async fn pump(
        self: Arc<Self>,
        session: Arc<Session>,
        mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
        exit_rx: tokio::sync::oneshot::Receiver<(Option<i32>, Option<i32>)>,
        pid: Option<u32>,
    ) {
        let mut carry: Vec<u8> = Vec::new();
        let mut last_emit = Instant::now() - OUTPUT_WINDOW;
        while let Some(first) = rx.recv().await {
            let mut bytes = std::mem::take(&mut carry);
            bytes.extend_from_slice(&first);
            let since = last_emit.elapsed();
            if since < OUTPUT_WINDOW {
                let deadline = tokio::time::Instant::now() + (OUTPUT_WINDOW - since);
                while let Ok(Some(more)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                    bytes.extend_from_slice(&more);
                }
            }
            while let Ok(more) = rx.try_recv() {
                bytes.extend_from_slice(&more);
            }
            let valid = match std::str::from_utf8(&bytes) {
                Ok(_) => bytes.len(),
                Err(error) if error.error_len().is_none() => error.valid_up_to(),
                Err(_) => bytes.len(),
            };
            carry = bytes.split_off(valid);
            let data = String::from_utf8_lossy(&bytes).into_owned();
            if data.is_empty() {
                continue;
            }
            last_emit = Instant::now();
            self.emit_output(&session, data, pid);
        }
        if !carry.is_empty() {
            let data = String::from_utf8_lossy(&carry).into_owned();
            self.emit_output(&session, data, pid);
        }
        let (exit_code, exit_signal) = exit_rx.await.unwrap_or((None, None));
        let event = {
            let mut state = lock(&session.state);
            if state.closed || state.pid != pid {
                return;
            }
            state.status = "exited";
            state.exit_code = exit_code;
            state.exit_signal = exit_signal;
            state.writer = None;
            state.master = None;
            state.killer = None;
            state.running_subprocess = false;
            register_processes(&session, Vec::new());
            let sequence = state.advance();
            session.event(
                "exited",
                sequence,
                json!({"exitCode": exit_code, "exitSignal": exit_signal}),
            )
        };
        self.publish(&session, event, true);
        self.schedule_persist(&session);
    }

    fn emit_output(self: &Arc<Self>, session: &Arc<Session>, data: String, pid: Option<u32>) {
        let event = {
            let mut state = lock(&session.state);
            if state.closed || state.pid != pid {
                return;
            }
            let mut pending = std::mem::take(&mut state.pending_sequence);
            let visible = history::sanitize_chunk(&mut pending, &data);
            state.pending_sequence = pending;
            state.history.append(&visible);
            let sequence = state.advance();
            state.deltas.push_back((sequence, visible));
            while state.deltas.len() > MAX_OUTPUT_DELTA_ENTRIES {
                if let Some((evicted, _)) = state.deltas.pop_front() {
                    state.delta_base = evicted;
                }
            }
            session.event("output", sequence, json!({"data": data}))
        };
        self.publish(session, event, false);
        self.schedule_persist(session);
    }

    fn ensure_poller(self: &Arc<Self>) {
        let mut poller = lock(&self.poller);
        if poller.as_ref().is_some_and(|p| !p.is_finished()) {
            return;
        }
        let this = self.clone();
        *poller = Some(tokio::spawn(async move { this.poll_activity().await }));
    }

    /// `pollSubprocessActivity`: once a second while a session runs.
    async fn poll_activity(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let running: Vec<Arc<Session>> = lock(&self.sessions)
                .values()
                .filter(|s| lock(&s.state).status == "running")
                .cloned()
                .collect();
            if running.is_empty() {
                return;
            }
            let Some(table) = process_table().await else {
                continue;
            };
            for session in running {
                let event = {
                    let mut state = lock(&session.state);
                    let Some(pid) = state.pid else { continue };
                    if state.closed || state.status != "running" {
                        continue;
                    }
                    let (running_sub, label) = inspect_subprocess(&table, pid, &state.shell);
                    register_processes(
                        &session,
                        if running_sub {
                            table.descendants(pid)
                        } else {
                            Vec::new()
                        },
                    );
                    if state.running_subprocess == running_sub && state.child_label == label {
                        continue;
                    }
                    state.running_subprocess = running_sub;
                    state.child_label = label;
                    let sequence = state.advance();
                    let label = state.label(&session.terminal_id);
                    session.event(
                        "activity",
                        sequence,
                        json!({"hasRunningSubprocess": running_sub, "label": label}),
                    )
                };
                self.publish(&session, event, true);
            }
        }
    }

    fn new_session(&self, thread_id: &str, terminal_id: &str, input: &Value) -> Arc<Session> {
        let generation = format!(
            "{}:{}",
            self.id,
            self.generations.fetch_add(1, Ordering::Relaxed) + 1
        );
        let history = History::new(&self.read_history(thread_id, terminal_id));
        Arc::new(Session {
            thread_id: thread_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
            events: broadcast::channel(1024).0,
            file: Mutex::new(()),
            state: Mutex::new(State {
                cwd: input["cwd"].as_str().unwrap_or_default().to_owned(),
                worktree_path: input["worktreePath"].as_str().map(str::to_owned),
                status: "starting",
                pid: None,
                history,
                pending_sequence: String::new(),
                exit_code: None,
                exit_signal: None,
                running_subprocess: false,
                child_label: None,
                updated_at: crate::time::now_iso(),
                sequence: 0,
                generation,
                cols: input["cols"]
                    .as_u64()
                    .map_or(DEFAULT_OPEN_COLS, |c| c as u16),
                rows: input["rows"]
                    .as_u64()
                    .map_or(DEFAULT_OPEN_ROWS, |r| r as u16),
                writer: None,
                master: None,
                killer: None,
                reaped: Arc::default(),
                deltas: VecDeque::new(),
                delta_base: 0,
                startup_error: None,
                persist_scheduled: false,
                persisted: None,
                closed: false,
                shell: String::new(),
                env: runtime_env(input),
                stop_on_settle: input["stopOnSettle"] == true,
                input_count: 0,
            }),
        })
    }

    /// Every terminal's summary (`listMetadata`).
    pub fn list_metadata(&self) -> Vec<Value> {
        lock(&self.sessions)
            .values()
            .map(|session| session.summary_locked(&lock(&session.state)))
            .collect()
    }

    pub fn is_running(&self, input: &Value) -> bool {
        self.session(
            input["threadId"].as_str().unwrap_or_default(),
            input["terminalId"].as_str().unwrap_or_default(),
        )
        .is_some_and(|session| lock(&session.state).status == "running")
    }

    /// `terminal.open`: starts the session, or returns the running one (restarting an exited one).
    pub fn open(
        self: &Arc<Self>,
        input: &Value,
        terminal_shell: Option<String>,
    ) -> Result<Value, TerminalError> {
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        let terminal_id = input["terminalId"].as_str().unwrap_or_default();
        let cwd = input["cwd"].as_str().unwrap_or_default();
        Self::assert_cwd(cwd)?;
        if let Some(session) = self.session(thread_id, terminal_id) {
            let env = runtime_env(input);
            let current = {
                let mut state = lock(&session.state);
                state.set_stop_on_settle(input);
                let worktree_path = match input.get("worktreePath") {
                    Some(path) => path.as_str().map(str::to_owned),
                    None => state.worktree_path.clone(),
                };
                let same =
                    state.cwd == cwd && state.env == env && state.worktree_path == worktree_path;
                state.worktree_path = worktree_path;
                same && state.status == "running"
            };
            if current {
                if let (Some(cols), Some(rows)) = (input["cols"].as_u64(), input["rows"].as_u64()) {
                    self.resize_session(&session, cols as u16, rows as u16);
                }
                return Ok(session.snapshot_locked(&lock(&session.state)));
            }
            // A shell that ended, or one started elsewhere or with another environment, is
            // replaced, and its output goes with it.
            Self::stop_shell(&session);
            {
                let mut state = lock(&session.state);
                state.status = "exited";
                state.cwd = cwd.to_owned();
                state.env = env;
                state.cols = input["cols"]
                    .as_u64()
                    .map_or(state.cols, |cols| cols as u16);
                state.rows = input["rows"]
                    .as_u64()
                    .map_or(state.rows, |rows| rows as u16);
                state.history = History::new("");
                state.pending_sequence.clear();
                state.deltas.clear();
                state.delta_base = state.sequence;
                state.generation = format!(
                    "{}:{}",
                    self.id,
                    self.generations.fetch_add(1, Ordering::Relaxed) + 1
                );
            }
            self.persist(&session, true);
            self.start(&session, input, terminal_shell)?;
            return Ok(self.announce_start(&session));
        }
        let session = self.new_session(thread_id, terminal_id, input);
        lock(&self.sessions).insert(
            (thread_id.to_owned(), terminal_id.to_owned()),
            session.clone(),
        );
        if let Err(error) = self.start(&session, input, terminal_shell) {
            lock(&self.sessions).remove(&(thread_id.to_owned(), terminal_id.to_owned()));
            return Err(error);
        }
        Ok(self.announce_start(&session))
    }

    fn announce_start(&self, session: &Session) -> Value {
        let (snapshot, event) = {
            let mut state = lock(&session.state);
            let sequence = state.advance();
            let snapshot = session.snapshot_locked(&state);
            (
                snapshot.clone(),
                session.event("started", sequence, json!({"snapshot": snapshot})),
            )
        };
        self.publish(session, event, true);
        snapshot
    }

    /// Ends the terminal's shell, by force if it does not leave in time.
    fn stop_shell(session: &Session) {
        let (killer, pid, reaped) = {
            let mut state = lock(&session.state);
            register_processes(session, Vec::new());
            state.writer = None;
            state.master = None;
            (state.killer.take(), state.pid.take(), state.reaped.clone())
        };
        let Some(mut killer) = killer else { return };
        let _ = killer.kill();
        tokio::spawn(async move {
            tokio::time::sleep(KILL_GRACE).await;
            if let Some(pid) = pid
                && !reaped.load(Ordering::SeqCst)
            {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        });
    }

    /// `terminal.attach` / `terminal.observe`: the snapshot, then live events after it.
    pub fn attach(
        self: &Arc<Self>,
        input: &Value,
        open: bool,
        terminal_shell: Option<String>,
    ) -> Result<mpsc::Receiver<Vec<Value>>, TerminalError> {
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        let terminal_id = input["terminalId"].as_str().unwrap_or_default();
        let existing = self.session(thread_id, terminal_id);
        let session = match existing {
            Some(session) => {
                let not_running = lock(&session.state).status != "running";
                if open
                    && not_running
                    && input["restartIfNotRunning"].as_bool() == Some(true)
                    && input["cwd"].is_string()
                {
                    self.open(input, terminal_shell)?;
                } else if open
                    && let (Some(cols), Some(rows)) =
                        (input["cols"].as_u64(), input["rows"].as_u64())
                {
                    self.resize_session(&session, cols as u16, rows as u16);
                }
                // Resuming replays the first attach, which can predate a newer setting.
                if open && input["resume"] != true {
                    lock(&session.state).set_stop_on_settle(input);
                }
                session
            }
            None if open && input["cwd"].is_string() => {
                self.open(input, terminal_shell)?;
                self.session(thread_id, terminal_id)
                    .ok_or(TerminalError::Lookup {
                        thread_id: thread_id.to_owned(),
                        terminal_id: terminal_id.to_owned(),
                    })?
            }
            None => {
                return Err(TerminalError::Lookup {
                    thread_id: thread_id.to_owned(),
                    terminal_id: terminal_id.to_owned(),
                });
            }
        };
        let (snapshot, mut events) = {
            let state = lock(&session.state);
            (
                session.snapshot_for_attach(&state, input),
                session.events.subscribe(),
            )
        };
        let through = snapshot["sequence"].as_u64().unwrap_or(0);
        let (tx, rx) = mpsc::channel::<Vec<Value>>(64);
        let _ = tx.try_send(vec![json!({"type": "snapshot", "snapshot": snapshot})]);
        let watched = session.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => break,
                    event = events.recv() => match event {
                        Ok(first) => {
                            let mut batch = Vec::new();
                            let mut next = Some(first);
                            while let Some(event) = next.take() {
                                if event["sequence"].as_u64().is_none_or(|s| s > through) {
                                    batch.push(to_attach_event(event));
                                }
                                next = events.try_recv().ok();
                            }
                            let closed = batch.iter().any(|e| e["type"] == "closed");
                            if !batch.is_empty() && tx.send(batch).await.is_err() {
                                break;
                            }
                            if closed {
                                // The stream stays open, as T3's does, until the client leaves.
                                tx.closed().await;
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // Too far behind: resend a full snapshot so the client stays correct.
                            let snapshot = watched.snapshot_locked(&lock(&watched.state));
                            if tx.send(vec![json!({"type": "snapshot", "snapshot": snapshot})]).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            tx.closed().await;
                            break;
                        }
                    },
                }
            }
        });
        Ok(rx)
    }

    /// `terminal.write`.
    pub fn write(&self, input: &Value) -> Result<(), TerminalError> {
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        let terminal_id = input["terminalId"].as_str().unwrap_or_default();
        let expected_pid = input["expectedPid"].as_u64();
        let Some(session) = self.session(thread_id, terminal_id) else {
            if expected_pid.is_some() {
                return Err(TerminalError::ProcessChanged);
            }
            return Err(TerminalError::Lookup {
                thread_id: thread_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
            });
        };
        let mut state = lock(&session.state);
        if let Some(expected) = expected_pid
            && (state.pid.map(u64::from) != Some(expected) || state.status != "running")
        {
            return Err(TerminalError::ProcessChanged);
        }
        if state.status != "running" || state.writer.is_none() {
            if state.status == "exited" {
                return Ok(());
            }
            return Err(TerminalError::NotRunning {
                thread_id: thread_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
            });
        }
        let data = input["data"].as_str().unwrap_or_default();
        let bytes: Vec<u8> = if input["binary"].as_bool() == Some(true) {
            data.chars().map(|c| c as u32 as u8).collect()
        } else {
            data.as_bytes().to_vec()
        };
        let pid = state.pid.unwrap_or(0);
        state.input_count += 1;
        let writer = state.writer.as_mut().expect("checked");
        writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .map_err(|e| TerminalError::Write {
                thread_id: thread_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
                pid,
                cause: e.to_string(),
            })
    }

    fn resize_session(&self, session: &Arc<Session>, cols: u16, rows: u16) {
        let event = {
            let mut state = lock(&session.state);
            if state.cols == cols && state.rows == rows {
                return;
            }
            state.cols = cols;
            state.rows = rows;
            if let Some(master) = &state.master {
                let _ = master.resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
            let sequence = state.advance();
            let label = state.label(&session.terminal_id);
            session.event("activity", sequence, json!({"hasRunningSubprocess": state.running_subprocess, "label": label, "cols": cols, "rows": rows}))
        };
        self.publish(session, event, true);
    }

    /// `terminal.resize`: an unknown session is not an error.
    pub fn resize(&self, input: &Value) {
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        let terminal_id = input["terminalId"].as_str().unwrap_or_default();
        if let Some(session) = self.session(thread_id, terminal_id) {
            let cols = input["cols"]
                .as_u64()
                .unwrap_or(u64::from(DEFAULT_OPEN_COLS)) as u16;
            let rows = input["rows"]
                .as_u64()
                .unwrap_or(u64::from(DEFAULT_OPEN_ROWS)) as u16;
            self.resize_session(&session, cols, rows);
        }
    }

    /// `terminal.clear`.
    pub fn clear(self: &Arc<Self>, input: &Value) -> Result<(), TerminalError> {
        let thread_id = input["threadId"].as_str().unwrap_or_default();
        let terminal_id = input["terminalId"].as_str().unwrap_or_default();
        let Some(session) = self.session(thread_id, terminal_id) else {
            return Err(TerminalError::Lookup {
                thread_id: thread_id.to_owned(),
                terminal_id: terminal_id.to_owned(),
            });
        };
        let event = {
            let mut state = lock(&session.state);
            state.history.clear();
            state.deltas.clear();
            let pending = std::mem::take(&mut state.pending_sequence);
            let sequence = state.advance();
            state.delta_base = sequence;
            let mut extra = json!({});
            if !pending.is_empty() {
                extra["pendingControlSequence"] = json!(pending);
            }
            session.event("cleared", sequence, extra)
        };
        self.publish(&session, event, false);
        self.schedule_persist(&session);
        Ok(())
    }

    /// `terminal.close`: one terminal, or every terminal of the thread.
    pub async fn close(self: &Arc<Self>, input: &Value) {
        let thread_id = input["threadId"].as_str().unwrap_or_default().to_owned();
        let delete_history = input["deleteHistory"].as_bool() == Some(true);
        let targets: Vec<Arc<Session>> = match input["terminalId"].as_str() {
            Some(terminal_id) => self.session(&thread_id, terminal_id).into_iter().collect(),
            None => lock(&self.sessions)
                .values()
                .filter(|s| s.thread_id == thread_id)
                .cloned()
                .collect(),
        };
        for session in targets {
            lock(&session.state).closed = true;
            Self::stop_shell(&session);
            {
                let (this, session) = (self.clone(), session.clone());
                let _ = tokio::task::spawn_blocking(move || this.persist(&session, true)).await;
            }
            lock(&self.sessions).remove(&(session.thread_id.clone(), session.terminal_id.clone()));
            let event = {
                let sequence = lock(&session.state).advance();
                session.event("closed", sequence, json!({}))
            };
            let _ = session.events.send(event);
            let _ = self.metadata.send(json!({"type": "remove", "threadId": session.thread_id, "terminalId": session.terminal_id}));
            if delete_history && input["terminalId"].is_string() {
                let _file = lock(&session.file);
                self.delete_history(&session.thread_id, &session.terminal_id);
            }
        }
        if delete_history {
            match input["terminalId"].as_str() {
                // A closed or never-opened terminal's saved history goes too.
                Some(terminal_id) => self.delete_history(&thread_id, terminal_id),
                None => self.delete_all_history_for_thread(&thread_id),
            }
        }
    }

    /// `subscribeTerminalMetadata`.
    pub fn subscribe_metadata(self: &Arc<Self>) -> mpsc::Receiver<Vec<Value>> {
        let mut changes = self.metadata.subscribe();
        let terminals: Vec<Value> = lock(&self.sessions)
            .values()
            .map(|s| s.summary_locked(&lock(&s.state)))
            .collect();
        let (tx, rx) = mpsc::channel::<Vec<Value>>(64);
        let _ = tx.try_send(vec![
            json!({"type": "snapshot", "terminals": terminals, "managerId": self.id}),
        ]);
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tx.closed() => break,
                    change = changes.recv() => match change {
                        Ok(change) => {
                            if tx.send(vec![change]).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let terminals: Vec<Value> = lock(&this.sessions).values().map(|s| s.summary_locked(&lock(&s.state))).collect();
                            if tx.send(vec![json!({"type": "snapshot", "terminals": terminals, "managerId": this.id})]).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
        });
        rx
    }
}

fn to_attach_event(event: Value) -> Value {
    if event["type"] == "started" {
        return json!({"type": "snapshot", "snapshot": event["snapshot"]});
    }
    event
}

fn signal_number(status: &portable_pty::ExitStatus) -> i32 {
    match status.signal().unwrap_or_default() {
        "Hangup" => 1,
        "Interrupt" => 2,
        "Quit" => 3,
        "Killed" => 9,
        "Terminated" => 15,
        other => other.parse().unwrap_or(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_history_names_follow_t3() {
        assert_eq!(legacy_safe_thread_id("thread:1/é😀"), "thread_1____");
        assert_eq!(legacy_history_name("abc-1"), Some("abc-1.log".to_owned()));
        assert_eq!(legacy_history_name("Terminal_x"), None);
    }

    #[test]
    fn labels_like_ts() {
        assert_eq!(terminal_label("term-1"), "Terminal 1");
        assert_eq!(terminal_label("terminal-12"), "Terminal 12");
        assert_eq!(terminal_label("custom"), "custom");
    }

    #[test]
    fn subprocess_inspection() {
        let mut table = ProcessTable {
            children: HashMap::new(),
            command: HashMap::new(),
        };
        table.command.insert(10, "zsh".into());
        assert_eq!(inspect_subprocess(&table, 10, "/bin/zsh"), (false, None));
        table.command.insert(11, "vim".into());
        table.children.insert(10, vec![11]);
        assert_eq!(
            inspect_subprocess(&table, 10, "/bin/zsh"),
            (true, Some("vim".into()))
        );
    }

    #[test]
    fn excludes_server_env() {
        assert!(is_excluded_env("T3CODE_PORT"));
        assert!(is_excluded_env("tmux"));
        assert!(!is_excluded_env("PATH"));
    }
}
