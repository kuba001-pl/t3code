//! Workspace checkpoints for runs: `CheckpointService.ts` (baselines, captures, restores and stale
//! refs per scope, serialized per folder), `CheckpointCaptureService.ts` (the `checkpoint.capture`
//! effect that records a settled run's checkpoint) and `CheckpointDiffQuery.ts`
//! (`orchestration.getTurnDiff` / `getFullThreadDiff`).
//!
//! A thread has a root scope for its own folder and one per tracked repository it reaches
//! (`repository_scopes`); a repository's checkpoints are recorded only for runs that changed it.

// Errors carry the whole wire context and are built once per failed request.
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use futures_util::StreamExt as _;
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::Digest as _;

use super::engine::{OwnedCommand, Plan, Refusal};
use super::runtime::Orchestrator;
use super::sink::{Event, read_payload};
use super::{ids, parse_payload, str_field};
use crate::time::now_iso;
use crate::vcs::checkpoints::{self as git, Range};
use crate::vcs::process::VcsError;
use crate::workspace::{paths, thread_folders};

/// The provider turn waits on the baseline, so a workspace too slow for this starts without one.
const BASELINE_CAPTURE_BUDGET: Duration = Duration::from_secs(5);
/// Git processes are already capped server-wide; this keeps one thread from taking every slot.
const REPOSITORY_CONCURRENCY: usize = 6;
/// `CHECKPOINT_DIFF_TRUNCATED_MARKER`.
const TRUNCATED_MARKER: &str = "\n\n[truncated]";
/// Windows limits a command line to 32,767 characters; batches leave room for the rest.
const MAX_PATHSPEC_CHARS: usize = 24_000;
/// `RUN_STOPPED_BY_PROVIDER_REASON`.
const RUN_STOPPED_BY_PROVIDER_REASON: &str = "Stopped by the provider";

/// `scopeRef`: refs of a scope share a prefix made from its id.
pub fn scope_ref(scope_id: &str, name: &str) -> String {
    let digest = sha2::Sha256::digest(scope_id.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&hex[..32]);
    format!("{}/{key}/{name}", git::REFS_PREFIX)
}

/// `checkpointRefForScopeOrdinal`.
pub fn ordinal_ref(scope_id: &str, ordinal: i64) -> String {
    scope_ref(scope_id, &format!("ordinal/{ordinal}"))
}

// ---------------------------------------------------------------------------------------------
// Per-folder state

#[derive(Default)]
struct State {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Consecutive capture timeouts per folder (`captureTimeouts`).
    timeouts: Mutex<HashMap<String, u32>>,
    /// Captures finished per folder, and whether the last one was a post-turn timeout.
    last_captures: Mutex<HashMap<String, (u64, bool)>>,
    /// Per repository scope, its folder as of a run; unknown after a restart.
    repositories: Mutex<HashMap<String, RepositoryState>>,
}

#[derive(Debug, Clone)]
struct RepositoryState {
    ordinal: i64,
    /// The commit the folder matched exactly, whose snapshot ref need not exist until a turn
    /// changes the folder. `None`: the ordinal's ref holds its state.
    clean_head: Option<String>,
    /// Epoch seconds.
    seen_at: i64,
}

fn state() -> &'static State {
    static STATE: OnceLock<State> = OnceLock::new();
    STATE.get_or_init(State::default)
}

fn guard<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `withWorkspaceLock`: one checkpoint operation per folder at a time.
async fn lock(cwd: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let mutex = guard(&state().locks)
        .entry(cwd.to_owned())
        .or_default()
        .clone();
    mutex.lock_owned().await
}

fn captures_so_far(cwd: &str) -> u64 {
    guard(&state().last_captures).get(cwd).map_or(0, |c| c.0)
}

fn note_capture(cwd: &str, timed_out: bool) {
    let mut captures = guard(&state().last_captures);
    let count = captures.get(cwd).map_or(0, |c| c.0) + 1;
    captures.insert(cwd.to_owned(), (count, timed_out));
}

fn note_repository(scope_id: &str, ordinal: i64, clean_head: Option<String>) {
    let seen_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| i64::try_from(now.as_secs()).unwrap_or(0));
    guard(&state().repositories).insert(
        scope_id.to_owned(),
        RepositoryState {
            ordinal,
            clean_head,
            seen_at,
        },
    );
}

/// A capture error, or the baseline budget running out (`TimeoutError`).
#[derive(Debug)]
enum CaptureError {
    Git(git::Error),
    Budget,
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(error) => error.fmt(f),
            Self::Budget => f.write_str("TimeoutError: Operation timed out after 5 seconds"),
        }
    }
}

/// `captureWorkspaceCheckpoint`: counts timeouts per folder so repeated ones skip baselines.
async fn capture_workspace(
    input: &git::CaptureInput,
    baseline: bool,
) -> Result<Option<Range>, CaptureError> {
    let result = if baseline {
        match tokio::time::timeout(BASELINE_CAPTURE_BUDGET, git::capture_checkpoint(input)).await {
            Ok(result) => result.map_err(CaptureError::Git),
            Err(_) => Err(CaptureError::Budget),
        }
    } else {
        git::capture_checkpoint(input)
            .await
            .map_err(CaptureError::Git)
    };
    let cwd = input.cwd.as_str();
    let timed_out = match &result {
        Err(CaptureError::Budget) => true,
        Err(CaptureError::Git(error)) => error.is_timeout(),
        Ok(_) => false,
    };
    if timed_out {
        *guard(&state().timeouts).entry(cwd.to_owned()).or_insert(0) += 1;
        note_capture(cwd, !baseline);
    } else {
        guard(&state().timeouts).remove(cwd);
        note_capture(cwd, false);
    }
    result
}

fn skip_baseline_after_timeouts(scope_id: &str, cwd: &str, ordinal: i64) -> bool {
    let skip = guard(&state().timeouts).get(cwd).is_some_and(|n| *n >= 2);
    if skip {
        eprintln!(
            "orchestration V2 checkpoint baseline skipped after repeated capture timeouts \
             (scope {scope_id}, ordinal {ordinal})"
        );
    }
    skip
}

/// The fields of a checkpoint scope this module reads.
#[derive(Debug, Clone)]
pub struct Scope {
    pub id: String,
    pub thread_id: String,
    pub cwd: String,
}

impl Scope {
    pub fn from_payload(scope: &Value) -> Self {
        Self {
            id: str_field(scope, "id").unwrap_or_default().to_owned(),
            thread_id: str_field(scope, "threadId").unwrap_or_default().to_owned(),
            cwd: str_field(scope, "cwd").unwrap_or_default().to_owned(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Baselines

/// `captureBaseline` for the thread's own folder: the snapshot a turn starts from, copied from
/// `source` when no run since it has run. Bounded so a slow folder only delays the turn so long.
pub async fn capture_baseline(
    scope: &Scope,
    ordinal: i64,
    source: Option<i64>,
    exclude_paths: Vec<String>,
) -> Result<(), String> {
    if source.is_none() && skip_baseline_after_timeouts(&scope.id, &scope.cwd, ordinal) {
        return Ok(());
    }
    let _lock = lock(&scope.cwd).await;
    let failed = |cause: String| {
        format!(
            "Failed to capture checkpoint baseline {ordinal} for scope {}: {cause}",
            scope.id
        )
    };
    if !git::is_git_repository(&scope.cwd)
        .await
        .map_err(|e| failed(e.to_string()))?
    {
        return Ok(());
    }
    let checkpoint_ref = ordinal_ref(&scope.id, ordinal);
    if git::has_checkpoint_ref(&scope.cwd, &checkpoint_ref)
        .await
        .map_err(|e| failed(e.to_string()))?
    {
        return Ok(());
    }
    if let Some(source) = source {
        let copied = tokio::time::timeout(
            BASELINE_CAPTURE_BUDGET,
            git::copy_checkpoint_ref(&scope.cwd, &ordinal_ref(&scope.id, source), &checkpoint_ref),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
        if copied {
            return Ok(());
        }
    }
    if skip_baseline_after_timeouts(&scope.id, &scope.cwd, ordinal) {
        return Ok(());
    }
    let input = git::CaptureInput {
        cwd: scope.cwd.clone(),
        checkpoint_ref,
        previous_ref: None,
        exclude_paths,
    };
    match capture_workspace(&input, true).await {
        Ok(_) | Err(CaptureError::Git(git::Error::Unsupported(_))) => Ok(()),
        Err(error) => Err(failed(error.to_string())),
    }
}

/// `noteRepositoryBaseline`: a clean repository is only noted, which costs one status. One with
/// uncommitted work is snapshotted now, before the turn can change it.
async fn note_repository_baseline(
    scope: Scope,
    ordinal: i64,
    exclude_paths: Vec<String>,
) -> Result<(), git::Error> {
    let _lock = lock(&scope.cwd).await;
    // Usually the state its last run ended with, so most turns start without asking Git.
    if guard(&state().repositories)
        .get(&scope.id)
        .is_some_and(|known| known.ordinal == ordinal)
    {
        return Ok(());
    }
    let clean_head = git::resolve_clean_head(&scope.cwd).await?;
    if clean_head.is_none() {
        let checkpoint_ref = ordinal_ref(&scope.id, ordinal);
        if !git::has_checkpoint_ref(&scope.cwd, &checkpoint_ref).await? {
            git::capture_checkpoint(&git::CaptureInput {
                cwd: scope.cwd.clone(),
                checkpoint_ref,
                previous_ref: None,
                exclude_paths,
            })
            .await?;
        }
    }
    note_repository(&scope.id, ordinal, clean_head);
    Ok(())
}

/// `captureRepositoryBaselines`: all within one budget, so many repositories delay a turn no longer
/// than one. A repository that misses it has no baseline this turn.
async fn capture_repository_baselines(
    scopes: &[Scope],
    ordinal: i64,
    nested: &HashMap<String, Vec<String>>,
) {
    let mut captures = Vec::with_capacity(scopes.len());
    for scope in scopes {
        let exclude_paths = nested.get(&scope.id).cloned().unwrap_or_default();
        let id = scope.id.clone();
        let capture = note_repository_baseline(scope.clone(), ordinal, exclude_paths);
        captures.push(async move {
            match capture.await {
                Ok(()) | Err(git::Error::Unsupported(_)) => {}
                Err(cause) => eprintln!(
                    "orchestration V2 repository baseline capture failed (scope {id}): {cause}"
                ),
            }
        });
    }
    let all = futures_util::stream::iter(captures)
        .buffer_unordered(REPOSITORY_CONCURRENCY)
        .collect::<Vec<()>>();
    if tokio::time::timeout(BASELINE_CAPTURE_BUDGET, all)
        .await
        .is_err()
    {
        eprintln!(
            "orchestration V2 repository baselines ran out of time; the rest start without one \
             ({} repositories)",
            scopes.len()
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Repository scopes

/// What resolves the repositories a thread reaches.
#[derive(Debug, Clone)]
pub struct Reach {
    pub project_id: String,
    pub worktree_path: Option<String>,
}

impl Reach {
    pub fn of(thread: &Value) -> Self {
        Self {
            project_id: str_field(thread, "projectId")
                .unwrap_or_default()
                .to_owned(),
            worktree_path: str_field(thread, "worktreePath").map(str::to_owned),
        }
    }
}

/// `repositoryScopesIfReadable`: one scope per tracked Git folder the thread reaches now, under its
/// root scope. Ids depend only on the thread and the tracked path, so every run names the same
/// scope. `None` when the folders cannot be read: a rewind must not guess.
pub async fn repository_scopes_if_readable(
    engine: &super::engine::Engine,
    root_scope: &Value,
    reach: &Reach,
) -> Option<Vec<Value>> {
    let folders =
        thread_folders::repositories(engine, &reach.project_id, reach.worktree_path.as_deref())
            .await;
    let thread_id = str_field(root_scope, "threadId").unwrap_or_default();
    match folders {
        Ok(folders) => Some(
            folders
                .into_iter()
                .map(|folder| {
                    json!({
                        "id": ids::repository_scope(thread_id, folder.repository()),
                        "threadId": thread_id,
                        "runId": root_scope["runId"],
                        "nodeId": root_scope["nodeId"],
                        "parentScopeId": root_scope["id"],
                        "providerThreadId": root_scope["providerThreadId"],
                        "kind": "manual",
                        "ordinalWithinParent": 1,
                        "advancesAppRunCount": false,
                        "cwd": folder.path,
                        "label": folder.name,
                        "repositoryPath": folder.repository(),
                        "createdAt": root_scope["createdAt"],
                    })
                })
                .collect(),
        ),
        Err(cause) => {
            eprintln!(
                "orchestration V2 repository checkpoint scopes unavailable (thread {thread_id}): \
                 {cause}"
            );
            None
        }
    }
}

fn nested_paths<'a>(scopes: impl Iterator<Item = &'a Value>) -> HashMap<String, Vec<String>> {
    let named: Vec<(String, String)> = scopes
        .map(|scope| {
            let scope = Scope::from_payload(scope);
            (scope.id, scope.cwd)
        })
        .collect();
    thread_folders::nested(&named)
}

/// `probeRepository`: a failed probe is an operational error, not proof of no repository.
async fn probe_repository(scope: &Scope) -> &'static str {
    match git::is_git_repository(&scope.cwd).await {
        Ok(true) => "repository",
        Ok(false) => "missing",
        Err(cause) => {
            eprintln!(
                "orchestration V2 checkpoint repository probe failed (scope {}): {cause}",
                scope.id
            );
            "error"
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn checkpoint_record(
    scope: &Scope,
    ordinal: i64,
    run_id: Option<&str>,
    node_id: &str,
    parent: Option<String>,
    app_run_ordinal: Option<i64>,
    status: &str,
    files: Value,
    captured_at: &str,
) -> Value {
    json!({
        "id": ids::checkpoint(&scope.id, ordinal),
        "threadId": scope.thread_id,
        "scopeId": scope.id,
        "runId": run_id,
        "nodeId": node_id,
        "parentCheckpointId": parent,
        "ordinalWithinScope": ordinal,
        "appRunOrdinal": app_run_ordinal,
        "ref": ordinal_ref(&scope.id, ordinal),
        "status": status,
        "files": files,
        "capturedAt": captured_at,
    })
}

/// `materializeBaselineCheckpoint`: the record of a baseline, ready when its ref exists.
pub async fn materialize_baseline(
    scope: &Scope,
    ordinal: i64,
    node_id: &str,
    captured_at: &str,
    force_missing: bool,
) -> Value {
    let _lock = lock(&scope.cwd).await;
    let repository = if force_missing {
        "missing"
    } else {
        probe_repository(scope).await
    };
    let checkpoint_ref = ordinal_ref(&scope.id, ordinal);
    let status = if repository == "repository" {
        match git::has_checkpoint_ref(&scope.cwd, &checkpoint_ref).await {
            Ok(true) => "ready",
            Ok(false) => "missing",
            Err(cause) => {
                eprintln!(
                    "orchestration V2 baseline ref lookup failed ({checkpoint_ref}): {cause}"
                );
                "error"
            }
        }
    } else {
        repository
    };
    checkpoint_record(
        scope,
        ordinal,
        None,
        node_id,
        None,
        None,
        status,
        json!([]),
        captured_at,
    )
}

// ---------------------------------------------------------------------------------------------
// Captures

/// `TurnDiffFileSummary`.
#[derive(Debug, Clone)]
pub struct FileSummary {
    pub path: String,
    pub previous_path: Option<String>,
    pub additions: u64,
    pub deletions: u64,
}

/// `parseTurnDiffFilesFromNumstat`.
pub fn parse_numstat(numstat: &str) -> Vec<FileSummary> {
    static COUNTS: OnceLock<regex::Regex> = OnceLock::new();
    let counts = COUNTS.get_or_init(|| regex::Regex::new(r"^(\d+|-)\t(\d+|-)\t").expect("valid"));
    let records: Vec<&str> = numstat.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        index += 1;
        let Some(captures) = counts.captures(record) else {
            continue;
        };
        let mut path = record[captures[0].len()..].to_owned();
        let mut previous_path = None;
        if path.is_empty() {
            previous_path = records.get(index).map(|p| (*p).to_owned());
            path = records
                .get(index + 1)
                .map(|p| (*p).to_owned())
                .unwrap_or_default();
            index += 2;
        }
        if path.is_empty() {
            continue;
        }
        let binary = &captures[1] == "-" || crate::vcs::binary_format::is_binary_format(&path);
        files.push(FileSummary {
            additions: if binary {
                0
            } else {
                captures[1].parse().unwrap_or(0)
            },
            deletions: if binary {
                0
            } else {
                captures[2].parse().unwrap_or(0)
            },
            path,
            previous_path,
        });
    }
    files.sort_by(|a, b| crate::workspace::entries::locale_compare(&a.path, &b.path));
    files
}

/// `isGitImport`: a change no turn commit or edit authored.
fn is_git_import(file: &FileSummary, authored: Option<&HashSet<String>>) -> bool {
    authored.is_some_and(|authored| {
        !authored.contains(&file.path)
            && file
                .previous_path
                .as_ref()
                .is_none_or(|previous| !authored.contains(previous))
    })
}

/// Inputs of `capture` (`captureSummarized`).
pub struct CaptureRequest<'a> {
    pub scope: &'a Scope,
    pub run_id: Option<&'a str>,
    pub node_id: &'a str,
    pub ordinal: i64,
    pub app_run_ordinal: Option<i64>,
    pub captured_at: &'a str,
    pub force_missing: bool,
    pub captures_before_lock: Option<u64>,
    /// The commit a clean folder matches, which then needs no staging to snapshot.
    pub clean_head: Option<String>,
    pub exclude_paths: Vec<String>,
}

pub struct Captured {
    pub checkpoint: Value,
    /// The snapshot is there, but not what changed in it.
    pub summary_failed: bool,
}

/// `captureSummarized`: the run's checkpoint, with the files it changed since the one before.
pub async fn capture(request: &CaptureRequest<'_>) -> Captured {
    let scope = request.scope;
    let _lock = lock(&scope.cwd).await;
    let captures_before_lock = request
        .captures_before_lock
        .unwrap_or_else(|| captures_so_far(&scope.cwd));
    let parent = (request.ordinal > 0).then(|| ids::checkpoint(&scope.id, request.ordinal - 1));
    let checkpoint_ref = ordinal_ref(&scope.id, request.ordinal);
    let previous_ref = ordinal_ref(&scope.id, (request.ordinal - 1).max(0));
    let record = |status: &str, files: Value| Captured {
        checkpoint: checkpoint_record(
            scope,
            request.ordinal,
            request.run_id,
            request.node_id,
            parent.clone(),
            request.app_run_ordinal,
            status,
            files,
            request.captured_at,
        ),
        summary_failed: false,
    };
    let repository = if request.force_missing {
        "missing"
    } else {
        probe_repository(scope).await
    };
    if repository != "repository" {
        return record(repository, json!([]));
    }
    // Threads sharing a folder queue on its lock; one that waited out another's timeout would
    // only time out again.
    let timed_out_while_waiting = request.clean_head.is_none()
        && guard(&state().last_captures)
            .get(&scope.cwd)
            .is_some_and(|(count, timed_out)| *timed_out && *count > captures_before_lock);
    if timed_out_while_waiting {
        eprintln!(
            "orchestration V2 checkpoint capture skipped after a capture timed out in its folder \
             ({checkpoint_ref})"
        );
        return record("error", json!([]));
    }
    let captured = match &request.clean_head {
        None => {
            capture_workspace(
                &git::CaptureInput {
                    cwd: scope.cwd.clone(),
                    checkpoint_ref: checkpoint_ref.clone(),
                    previous_ref: (request.ordinal > 0).then(|| previous_ref.clone()),
                    exclude_paths: request.exclude_paths.clone(),
                },
                false,
            )
            .await
        }
        Some(head) => git::capture_head_checkpoint(&scope.cwd, &checkpoint_ref, head, None)
            .await
            .map(|()| None)
            .map_err(CaptureError::Git),
    };
    let range = match captured {
        Ok(range) => range,
        Err(CaptureError::Git(git::Error::Unsupported(_))) => return record("missing", json!([])),
        Err(cause) => {
            eprintln!(
                "orchestration V2 checkpoint capture failed (scope {}, {checkpoint_ref}): {cause}",
                scope.id
            );
            return record("error", json!([]));
        }
    };
    // A clean folder's snapshot did not read the checkpoint before it.
    let previous_exists = if request.clean_head.is_none() {
        range.is_some()
    } else {
        git::has_checkpoint_ref(&scope.cwd, &previous_ref)
            .await
            .unwrap_or_else(|cause| {
                eprintln!(
                    "orchestration V2 previous checkpoint ref lookup failed ({previous_ref}): \
                     {cause}"
                );
                false
            })
    };
    if !previous_exists || range.as_ref().is_some_and(|r| r.unchanged) {
        return record("ready", json!([]));
    }
    let numstat = git::diff_checkpoints(&git::DiffInput {
        cwd: scope.cwd.clone(),
        from_ref: previous_ref.clone(),
        to_ref: checkpoint_ref.clone(),
        numstat: true,
        range: range.clone(),
        // An earlier checkpoint can predate a nested folder getting its own scope.
        exclude_paths: request.exclude_paths.clone(),
        ..git::DiffInput::default()
    })
    .await;
    let authored =
        match git::list_authored_paths(&scope.cwd, &previous_ref, &checkpoint_ref, range.as_ref())
            .await
        {
            Ok(authored) => authored,
            Err(cause) => {
                eprintln!(
                    "orchestration V2 checkpoint authored paths failed ({checkpoint_ref}): {cause}"
                );
                None
            }
        };
    let files = match numstat {
        Ok(numstat) => Value::Array(
            parse_numstat(&numstat.text)
                .into_iter()
                .filter(|file| !is_git_import(file, authored.as_ref()))
                .map(|file| {
                    json!({
                        "path": file.path,
                        "kind": "modified",
                        "additions": file.additions,
                        "deletions": file.deletions,
                    })
                })
                .collect(),
        ),
        Err(cause) => {
            eprintln!(
                "orchestration V2 checkpoint diff summary failed ({checkpoint_ref}): {cause}"
            );
            return Captured {
                summary_failed: true,
                ..record("ready", json!([]))
            };
        }
    };
    record("ready", files)
}

/// What a run did to a tracked repository.
struct RepositoryCapture {
    /// The scope, unless it is already recorded as it is now.
    scope: Option<Value>,
    baseline: Option<Value>,
    checkpoint: Value,
}

struct RepositoryRequest {
    scope: Value,
    /// Whether the scope has to be recorded: it is new, or its folder moved or was renamed.
    changed: bool,
    run_id: String,
    node_id: String,
    ordinal: i64,
    captured_at: String,
    baseline_captured_at: String,
    baseline_recorded: bool,
    exclude_paths: Vec<String>,
}

/// `captureRepository`: a tracked repository's checkpoint for a run, with the baseline before it
/// unless that is recorded. `None` when the run left the repository as it found it: a project can
/// track dozens of repositories a turn never touches, and those cost no events or rows.
async fn capture_repository(request: RepositoryRequest) -> Option<RepositoryCapture> {
    let scope = Scope::from_payload(&request.scope);
    let baseline_ordinal = request.ordinal - 1;
    let captures_before_lock = captures_so_far(&scope.cwd);
    let clean_head = {
        let _lock = lock(&scope.cwd).await;
        let clean_head = git::resolve_clean_head(&scope.cwd).await.unwrap_or(None);
        let known = guard(&state().repositories)
            .get(&scope.id)
            .filter(|known| known.ordinal == baseline_ordinal)
            .cloned();
        let clean_at_start = known.as_ref().and_then(|known| known.clean_head.clone());
        if clean_head.is_some() && clean_at_start == clean_head {
            note_repository(&scope.id, request.ordinal, clean_head);
            return None;
        }
        let baseline_ref = ordinal_ref(&scope.id, baseline_ordinal);
        let baseline_exists = git::has_checkpoint_ref(&scope.cwd, &baseline_ref)
            .await
            .unwrap_or(false);
        if !baseline_exists {
            match (&known, &clean_at_start) {
                // The turn started on a clean folder; its snapshot was left until one was needed.
                (Some(known), Some(head)) => {
                    let _ = git::capture_head_checkpoint(
                        &scope.cwd,
                        &baseline_ref,
                        head,
                        Some(known.seen_at),
                    )
                    .await;
                }
                // How the turn started is unknown and nothing is uncommitted: nothing to show.
                _ if clean_head.is_some() => {
                    note_repository(&scope.id, request.ordinal, clean_head);
                    return None;
                }
                _ => {}
            }
        }
        clean_head
    };
    let baseline = if request.baseline_recorded {
        None
    } else {
        Some(
            materialize_baseline(
                &scope,
                baseline_ordinal,
                &request.node_id,
                &request.baseline_captured_at,
                false,
            )
            .await,
        )
    };
    let Captured {
        checkpoint,
        summary_failed,
    } = capture(&CaptureRequest {
        scope: &scope,
        run_id: Some(&request.run_id),
        node_id: &request.node_id,
        ordinal: request.ordinal,
        app_run_ordinal: None,
        captured_at: &request.captured_at,
        force_missing: false,
        captures_before_lock: Some(captures_before_lock),
        clean_head: clean_head.clone(),
        exclude_paths: request.exclude_paths,
    })
    .await;
    if checkpoint["status"] == "ready" {
        note_repository(&scope.id, request.ordinal, clean_head);
        // A pull or a commit of what was already there moves the snapshot and lists no file.
        if !summary_failed
            && checkpoint["files"].as_array().is_some_and(Vec::is_empty)
            && baseline
                .as_ref()
                .is_none_or(|baseline| baseline["status"] == "ready")
        {
            return None;
        }
    } else {
        guard(&state().repositories).remove(&scope.id);
    }
    Some(RepositoryCapture {
        scope: request.changed.then_some(request.scope),
        baseline,
        checkpoint,
    })
}

// ---------------------------------------------------------------------------------------------
// The `checkpoint.capture` effect

/// What `getCheckpointCaptureContext` reads.
struct CaptureContext {
    run: Option<Value>,
    root_node: Option<Value>,
    scope: Option<Value>,
    provider_thread: Option<Value>,
    preserved: Vec<i64>,
    side_chat: bool,
    reach: Reach,
    /// Every repository scope the thread has recorded so far.
    repository_scopes: Vec<Value>,
    /// Those whose baseline for this run is recorded.
    repository_scopes_with_baseline: HashSet<String>,
}

fn load_capture_context(
    connection: &Connection,
    thread_id: &str,
    run_id: &str,
    scope_id: &str,
) -> rusqlite::Result<Option<CaptureContext>> {
    let Some(thread) = read_payload(
        connection,
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    )?
    else {
        return Ok(None);
    };
    let run = read_payload(
        connection,
        "orchestration_v2_projection_runs",
        "run_id",
        run_id,
    )?
    .filter(|run| str_field(run, "threadId").is_none_or(|t| t == thread_id));
    let root_node = match run.as_ref().and_then(|r| str_field(r, "rootNodeId")) {
        Some(node) => read_payload(
            connection,
            "orchestration_v2_projection_nodes",
            "node_id",
            node,
        )?,
        None => None,
    };
    let scope = read_payload(
        connection,
        "orchestration_v2_projection_checkpoint_scopes",
        "scope_id",
        scope_id,
    )?
    .filter(|s| str_field(s, "threadId") == Some(thread_id));
    let provider_thread = match run.as_ref().and_then(|r| str_field(r, "providerThreadId")) {
        Some(id) => read_payload(
            connection,
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
            id,
        )?,
        None => None,
    };
    let baseline = run
        .as_ref()
        .and_then(|r| r["ordinal"].as_i64())
        .map(|o| (o - 1).max(0));
    let mut statement = connection.prepare(
        "SELECT ordinal_within_scope FROM orchestration_v2_projection_checkpoints
         WHERE thread_id = ?1 AND scope_id = ?2
           AND (status = 'ready' OR (status IN ('missing', 'error') AND run_id IS NOT NULL))
           AND ordinal_within_scope IN (0, ?3)",
    )?;
    let preserved = statement
        .query_map(rusqlite::params![thread_id, scope_id, baseline], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    let repository_scopes = manual_scopes(connection, thread_id)?;
    let repository_scopes_with_baseline = connection
        .prepare(
            "SELECT scope_id FROM orchestration_v2_projection_checkpoints
             WHERE +thread_id = ?1 AND ordinal_within_scope = ?2
               AND scope_id IN (SELECT scope_id FROM orchestration_v2_projection_checkpoint_scopes
                 WHERE thread_id = ?1 AND kind = 'manual')
               AND (status = 'ready' OR (status IN ('missing', 'error') AND run_id IS NOT NULL))",
        )?
        .query_map(
            rusqlite::params![thread_id, baseline.unwrap_or_default()],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    Ok(Some(CaptureContext {
        run,
        root_node,
        scope,
        provider_thread,
        preserved,
        side_chat: thread["lineage"]["sideChat"] == true,
        reach: Reach::of(&thread),
        repository_scopes,
        repository_scopes_with_baseline,
    }))
}

fn manual_scopes(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes
         WHERE thread_id = ?1 AND kind = 'manual' ORDER BY scope_id ASC",
    )?;
    let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
    let mut scopes = Vec::new();
    for row in rows {
        if let Ok(scope) = parse_payload(&row?) {
            scopes.push(scope);
        }
    }
    Ok(scopes)
}

fn is_settled(status: &str) -> bool {
    matches!(status, "completed" | "interrupted" | "cancelled" | "failed")
}

/// `CheckpointCaptureServiceV2.execute`: snapshots the settled run's folder and records its
/// checkpoint, with the baselines it materializes and its checkpoint turn item.
#[allow(clippy::too_many_lines)]
pub async fn execute_capture(
    orchestrator: &Arc<Orchestrator>,
    thread_id: &str,
    command_id: &str,
    run_id: &str,
    scope_id: &str,
) -> Result<(), String> {
    let (owned_thread, owned_run, owned_scope) =
        (thread_id.to_owned(), run_id.to_owned(), scope_id.to_owned());
    let context = orchestrator
        .engine
        .read(move |connection| {
            load_capture_context(connection, &owned_thread, &owned_run, &owned_scope)
        })
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("Thread {thread_id} was not found."))?;
    let run_status = context
        .run
        .as_ref()
        .and_then(|run| str_field(run, "status"))
        .unwrap_or_default()
        .to_owned();
    // A checkpoint on a settled run proves this at-least-once effect already committed.
    if context
        .run
        .as_ref()
        .is_some_and(|run| !run["checkpointId"].is_null())
        && is_settled(&run_status)
    {
        return Ok(());
    }
    if run_status == "rolled_back" {
        return Ok(());
    }
    let incomplete = || {
        format!(
            "CheckpointCaptureExecutionError: The persisted checkpoint capture target is incomplete or was discarded. (thread {thread_id}, run {run_id}, scope {scope_id})"
        )
    };
    let (Some(run), Some(root_node), Some(scope_payload), Some(provider_thread)) = (
        context.run.as_ref(),
        context.root_node.as_ref(),
        context.scope.as_ref(),
        context.provider_thread.as_ref(),
    ) else {
        return Err(incomplete());
    };
    if (run_status != "waiting" && !is_settled(&run_status))
        || str_field(root_node, "checkpointScopeId") != str_field(scope_payload, "id")
    {
        return Err(incomplete());
    }
    let scope = Scope::from_payload(scope_payload);
    let captured_at = now_iso();
    let ordinal = run["ordinal"].as_i64().unwrap_or(1);
    let baseline_ordinal = (ordinal - 1).max(0);
    let node_id = str_field(root_node, "id").unwrap_or_default().to_owned();
    let requested_at = str_field(run, "requestedAt")
        .unwrap_or(&captured_at)
        .to_owned();
    let preserved = |n: i64| context.preserved.contains(&n);
    let side_chat = context.side_chat;

    // The tracked Git folders the thread reaches now. One added since the turn began has no
    // baseline, so its first checkpoint lists no files; one removed is simply not captured.
    let repositories = if side_chat {
        Vec::new()
    } else {
        repository_scopes_if_readable(&orchestrator.engine, scope_payload, &context.reach)
            .await
            .unwrap_or_default()
    };
    let nested = if repositories.is_empty() {
        HashMap::new()
    } else {
        nested_paths(std::iter::once(scope_payload).chain(&repositories))
    };
    let mut repository_captures = Vec::with_capacity(repositories.len());
    for mut prepared in repositories {
        let id = str_field(&prepared, "id").unwrap_or_default().to_owned();
        let recorded = context
            .repository_scopes
            .iter()
            .find(|recorded| str_field(recorded, "id") == Some(&id));
        let changed = recorded.is_none_or(|recorded| {
            recorded["cwd"] != prepared["cwd"] || recorded["label"] != prepared["label"]
        });
        // A recorded scope keeps the run that first used it; only a renamed folder rewrites it.
        if let Some(recorded) = recorded {
            for key in ["runId", "nodeId", "createdAt"] {
                prepared[key] = recorded[key].clone();
            }
        }
        repository_captures.push(capture_repository(RepositoryRequest {
            scope: prepared,
            changed,
            run_id: run_id.to_owned(),
            node_id: node_id.clone(),
            ordinal,
            captured_at: captured_at.clone(),
            baseline_captured_at: requested_at.clone(),
            baseline_recorded: context.repository_scopes_with_baseline.contains(&id),
            exclude_paths: nested.get(&id).cloned().unwrap_or_default(),
        }));
    }
    let root = async {
        let captures_before_lock = captures_so_far(&scope.cwd);
        let thread_start = if baseline_ordinal == 0 || preserved(0) {
            None
        } else {
            Some(materialize_baseline(&scope, 0, &node_id, &requested_at, side_chat).await)
        };
        let baseline = if preserved(baseline_ordinal) {
            None
        } else {
            Some(
                materialize_baseline(&scope, baseline_ordinal, &node_id, &requested_at, side_chat)
                    .await,
            )
        };
        let captured = capture(&CaptureRequest {
            scope: &scope,
            run_id: Some(run_id),
            node_id: &node_id,
            ordinal,
            app_run_ordinal: Some(ordinal),
            captured_at: &captured_at,
            force_missing: side_chat,
            captures_before_lock: Some(captures_before_lock),
            clean_head: None,
            exclude_paths: nested.get(&scope.id).cloned().unwrap_or_default(),
        })
        .await;
        (thread_start, baseline, captured.checkpoint)
    };
    let ((thread_start, baseline, checkpoint), repository_captures) = tokio::join!(
        root,
        futures_util::stream::iter(repository_captures)
            .buffered(REPOSITORY_CONCURRENCY)
            .collect::<Vec<_>>()
    );

    let driver = str_field(provider_thread, "driver")
        .unwrap_or_default()
        .to_owned();
    let instance = str_field(run, "providerInstanceId").map(str::to_owned);
    let provider_thread_id = str_field(provider_thread, "id")
        .unwrap_or_default()
        .to_owned();
    let active_attempt = run["activeAttemptId"].clone();
    let lock = orchestrator.engine.thread_lock(thread_id);
    let _guard = lock.lock().await;
    let (owned_thread, owned_run) = (thread_id.to_owned(), run_id.to_owned());
    let root_node = root_node.clone();
    orchestrator
        .engine
        .command(
            OwnedCommand {
                command_id: command_id.to_owned(),
                command_type: "checkpoint.capture".into(),
                thread_id: thread_id.to_owned(),
            },
            move |connection| {
                let sql = |e: rusqlite::Error| Refusal(e.to_string());
                let current = read_payload(
                    connection,
                    "orchestration_v2_projection_runs",
                    "run_id",
                    &owned_run,
                )
                .map_err(sql)?;
                let Some(current) = current else {
                    return Ok(Plan::default());
                };
                if current["activeAttemptId"] != active_attempt {
                    return Ok(Plan::default());
                }
                let status = str_field(&current, "status").unwrap_or_default().to_owned();
                let legacy_waiting = status == "waiting";
                if !legacy_waiting && !is_settled(&status) {
                    return Ok(Plan::default());
                }
                // A Stop accepted once the provider's turn had ended stored only its request.
                let stop_signals: Vec<(String, Value)> = if !legacy_waiting && status != "completed"
                {
                    Vec::new()
                } else {
                    let mut statement = connection
                        .prepare(
                            "SELECT type, payload_json FROM orchestration_v2_projection_turn_items
                             WHERE thread_id = ?1 AND run_id = ?2
                               AND type IN ('run_interrupt_request', 'run_interrupt_result')
                               AND json_extract(payload_json, '$.status') IN ('completed', 'interrupted')
                             ORDER BY ordinal ASC",
                        )
                        .map_err(sql)?;
                    statement
                        .query_map(rusqlite::params![owned_thread, owned_run], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })
                        .map_err(sql)?
                        .filter_map(Result::ok)
                        .filter_map(|(kind, text)| parse_payload(&text).ok().map(|p| (kind, p)))
                        .collect()
                };
                let stop_request = if stop_signals
                    .iter()
                    .any(|(kind, _)| kind == "run_interrupt_result")
                {
                    None
                } else {
                    stop_signals
                        .iter()
                        .find(|(kind, _)| kind == "run_interrupt_request")
                        .map(|(_, item)| item.clone())
                };
                let settled_status = if stop_request.is_some() {
                    "interrupted"
                } else {
                    "completed"
                };
                let settles_run = legacy_waiting || stop_request.is_some();
                let at = captured_at.as_str();
                let tag = |event: Event| event.node(Some(&node_id)).instance(instance.as_deref());
                let mut events = Vec::new();
                // The thread's own records come last: a client that takes the latest ordinal-0
                // baseline gets the thread's.
                for repository in repository_captures.iter().flatten() {
                    if let Some(scope) = &repository.scope {
                        events.push(
                            tag(Event::new(&owned_thread, "checkpoint-scope.created", at, scope.clone()))
                                .run(Some(&owned_run)),
                        );
                    }
                    for checkpoint in repository.baseline.iter().chain([&repository.checkpoint]) {
                        events.push(
                            tag(Event::new(&owned_thread, "checkpoint.captured", at, checkpoint.clone()))
                                .run(str_field(checkpoint, "runId"))
                                .driver(Some(&driver)),
                        );
                    }
                }
                for baseline in [thread_start.as_ref(), baseline.as_ref()].into_iter().flatten() {
                    events.push(
                        tag(Event::new(&owned_thread, "checkpoint.captured", at, baseline.clone()))
                            .driver(Some(&driver)),
                    );
                }
                events.push(
                    tag(Event::new(&owned_thread, "checkpoint.captured", at, checkpoint.clone()))
                        .run(Some(&owned_run))
                        .driver(Some(&driver)),
                );
                let checkpoint_id = str_field(&checkpoint, "id").unwrap_or_default().to_owned();
                let item_key = format!("checkpoint:{checkpoint_id}");
                let run_ordinal = current["ordinal"].as_i64().unwrap_or(ordinal);
                events.push(
                    tag(Event::new(
                        &owned_thread,
                        "turn-item.updated",
                        at,
                        json!({
                            "id": format!(
                                "turn-item:provider:{driver}:native-item:{}",
                                ids::enc(&item_key)
                            ),
                            "threadId": owned_thread,
                            "runId": owned_run,
                            "nodeId": node_id,
                            "providerThreadId": provider_thread_id,
                            "providerTurnId": root_node["providerTurnId"],
                            "nativeItemRef": null,
                            "parentItemId": null,
                            "ordinal": run_ordinal * 100 + 99,
                            "status": "completed",
                            "title": null,
                            "startedAt": at,
                            "completedAt": at,
                            "updatedAt": at,
                            "type": "checkpoint",
                            "checkpointId": checkpoint_id,
                            "scopeId": checkpoint["scopeId"],
                            "files": checkpoint["files"],
                        }),
                    ))
                    .run(Some(&owned_run))
                    .driver(Some(&driver)),
                );
                if let Some(request) = &stop_request {
                    events.push(
                        tag(Event::new(
                            &owned_thread,
                            "turn-item.updated",
                            at,
                            json!({
                                "id": ids::run_signal_item(&owned_run, "interrupt-result"),
                                "threadId": owned_thread,
                                "runId": owned_run,
                                "nodeId": node_id,
                                "providerThreadId": provider_thread_id,
                                "providerTurnId": root_node["providerTurnId"],
                                "nativeItemRef": null,
                                "parentItemId": ids::run_signal_item(&owned_run, "interrupt-request"),
                                "ordinal": run_ordinal * 100 + 98,
                                "status": "interrupted",
                                "title": "Interrupted",
                                "startedAt": at,
                                "completedAt": at,
                                "updatedAt": at,
                                "type": "run_interrupt_result",
                                "message": str_field(request, "message")
                                    .unwrap_or(RUN_STOPPED_BY_PROVIDER_REASON),
                            }),
                        ))
                        .run(Some(&owned_run)),
                    );
                }
                let mut updated = current.clone();
                if let Some(object) = updated.as_object_mut() {
                    // Cohort writes made after capture loaded the run are kept as they are.
                    object.remove("delegatedCompletion");
                }
                if settles_run {
                    updated["status"] = json!(settled_status);
                    updated["completedAt"] = json!(at);
                }
                updated["checkpointId"] = json!(checkpoint_id);
                events.push(tag(Event::new(&owned_thread, "run.updated", at, updated)).run(Some(&owned_run)));
                if settles_run {
                    let mut node = root_node.clone();
                    node["status"] = json!(settled_status);
                    node["completedAt"] = json!(at);
                    node["checkpointScopeId"] = json!(scope.id);
                    events.push(tag(Event::new(&owned_thread, "node.updated", at, node)).run(Some(&owned_run)));
                }
                Ok(Plan {
                    events,
                    effects: Vec::new(),
                })
            },
        )
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------------------------
// Turn start

/// `findBaselineSourceOrdinal`: an earlier checkpoint that still holds this run's baseline,
/// when the runs between were queued messages promoted to steer the run that owns it.
pub fn baseline_source_ordinal(
    connection: &Connection,
    thread_id: &str,
    ordinal: i64,
) -> rusqlite::Result<Option<i64>> {
    let runs = super::mutations::runs(connection, thread_id).unwrap_or_default();
    let mut earlier: Vec<&Value> = runs
        .iter()
        .filter(|run| run["ordinal"].as_i64().is_some_and(|o| o < ordinal))
        .collect();
    earlier.sort_by_key(|run| run["ordinal"].as_i64());
    let mut owners: Vec<Option<String>> = Vec::new();
    let mut expected = ordinal - 1;
    while let Some(previous) = earlier.pop() {
        if previous["ordinal"].as_i64() != Some(expected) {
            return Ok(None);
        }
        let prompt = if str_field(previous, "status") == Some("cancelled")
            && previous["checkpointId"].is_null()
        {
            read_payload(
                connection,
                "orchestration_v2_projection_turn_items",
                "item_id",
                &ids::user_turn_item(str_field(previous, "userMessageId").unwrap_or_default()),
            )
            .ok()
            .flatten()
        } else {
            None
        };
        if let Some(prompt) = prompt
            && str_field(&prompt, "type") == Some("user_message")
            && str_field(&prompt, "inputIntent") == Some("promoted_queued_to_steer")
        {
            owners.push(str_field(&prompt, "runId").map(str::to_owned));
            expected -= 1;
            continue;
        }
        let previous_id = str_field(previous, "id");
        let checkpoint = if !owners.is_empty()
            && owners.iter().all(|owner| owner.as_deref() == previous_id)
            && !previous["checkpointId"].is_null()
            && matches!(
                str_field(previous, "status"),
                Some("completed" | "interrupted" | "cancelled")
            ) {
            read_payload(
                connection,
                "orchestration_v2_projection_checkpoints",
                "checkpoint_id",
                str_field(previous, "checkpointId").unwrap_or_default(),
            )?
        } else {
            None
        };
        return Ok(checkpoint.and_then(|checkpoint| {
            (str_field(&checkpoint, "status") == Some("ready")
                && str_field(&checkpoint, "runId") == previous_id
                && checkpoint["appRunOrdinal"].as_i64() == Some(expected))
            .then_some(expected)
        }));
    }
    Ok(None)
}

/// `RunExecutionService.captureBaseline`: before a run's provider turn starts, the thread's
/// folder is snapshotted as the run's baseline. Side chats share the parent's worktree, so they
/// take none. A failure only means the run starts without one.
pub async fn capture_run_baseline(engine: &super::engine::Engine, run_id: &str) {
    let owned = run_id.to_owned();
    let loaded = engine
        .read(move |connection| {
            let Some(run) = read_payload(
                connection,
                "orchestration_v2_projection_runs",
                "run_id",
                &owned,
            )?
            else {
                return Ok(None);
            };
            let thread_id = str_field(&run, "threadId").unwrap_or_default().to_owned();
            let thread = read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                &thread_id,
            )?;
            if thread
                .as_ref()
                .is_none_or(|thread| thread["lineage"]["sideChat"] == true)
            {
                return Ok(None);
            }
            let Some(node) = read_payload(
                connection,
                "orchestration_v2_projection_nodes",
                "node_id",
                str_field(&run, "rootNodeId").unwrap_or_default(),
            )?
            else {
                return Ok(None);
            };
            let Some(scope) = read_payload(
                connection,
                "orchestration_v2_projection_checkpoint_scopes",
                "scope_id",
                str_field(&node, "checkpointScopeId").unwrap_or_default(),
            )?
            else {
                return Ok(None);
            };
            let ordinal = run["ordinal"].as_i64().unwrap_or(1);
            let source = baseline_source_ordinal(connection, &thread_id, ordinal)?;
            let reach = thread.as_ref().map(Reach::of);
            Ok(reach.map(|reach| (scope, reach, ordinal, source)))
        })
        .await;
    let Ok(Some((root_scope, reach, ordinal, source))) = loaded else {
        return;
    };
    let scope = Scope::from_payload(&root_scope);
    let baseline = (ordinal - 1).max(0);
    let repositories = repository_scopes_if_readable(engine, &root_scope, &reach)
        .await
        .unwrap_or_default();
    let captured = if repositories.is_empty() {
        capture_baseline(&scope, baseline, source, Vec::new()).await
    } else {
        let nested = nested_paths(std::iter::once(&root_scope).chain(&repositories));
        let scopes: Vec<Scope> = repositories.iter().map(Scope::from_payload).collect();
        let excluded = nested.get(&scope.id).cloned().unwrap_or_default();
        // Side by side, so the repositories add no wait of their own.
        let (captured, ()) = tokio::join!(
            capture_baseline(&scope, baseline, source, excluded),
            capture_repository_baselines(&scopes, baseline, &nested),
        );
        captured
    };
    if let Err(cause) = captured {
        eprintln!(
            "orchestration V2 checkpoint baseline capture failed; starting provider without a \
             baseline (run {run_id}): {cause}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Restore and stale refs

/// A folder's rewind target: its scope and the checkpoint to restore.
pub struct RestoreTarget {
    pub scope: Scope,
    pub checkpoint_ref: String,
    pub status: String,
    pub ordinal: i64,
}

/// A failed restore (`CheckpointRestoreError`), keeping the Git error for the client message.
#[derive(Debug)]
pub struct RestoreError {
    pub scope_id: String,
    pub checkpoint_id: String,
    pub cause: Option<VcsError>,
    pub detail: String,
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Failed to restore checkpoint {} for scope {}: {}",
            self.checkpoint_id, self.scope_id, self.detail
        )
    }
}

/// `CheckpointService.restore`: every snapshot is checked before a folder changes, and each
/// folder is snapshotted first (`pre-rewind`), so a restore that fails puts back the ones already
/// restored.
///
/// `scopes` are every folder of the thread with checkpoints of its own: restoring one leaves the
/// others' alone.
pub async fn restore(targets: &[RestoreTarget], scopes: &[Value]) -> Result<(), RestoreError> {
    let failed = |target: &RestoreTarget, cause: Option<VcsError>, detail: String| RestoreError {
        scope_id: target.scope.id.clone(),
        checkpoint_id: ids::checkpoint(&target.scope.id, target.ordinal),
        cause,
        detail,
    };
    let from_git = |target: &RestoreTarget, error: git::Error| match error {
        git::Error::Vcs(vcs) => {
            let detail = vcs.message.clone();
            failed(target, Some(vcs), detail)
        }
        other => failed(target, None, other.to_string()),
    };
    for target in targets {
        if target.status != "ready" {
            return Err(failed(
                target,
                None,
                format!("Checkpoint status is {}.", target.status),
            ));
        }
        match git::has_checkpoint_ref(&target.scope.cwd, &target.checkpoint_ref).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(failed(
                    target,
                    None,
                    "Checkpoint ref is unavailable.".into(),
                ));
            }
            Err(error) => return Err(from_git(target, error)),
        }
    }
    let nested = nested_paths(scopes.iter());
    let mut snapshots: Vec<(&RestoreTarget, String)> = Vec::new();
    let excluded =
        |target: &RestoreTarget| nested.get(&target.scope.id).cloned().unwrap_or_default();
    let mut outcome = Ok(());
    for target in targets {
        let _lock = lock(&target.scope.cwd).await;
        let pre_rewind = scope_ref(&target.scope.id, "pre-rewind");
        let step = async {
            // One an earlier failed rewind left is still the only copy of how the folder was.
            let kept = git::has_checkpoint_ref(&target.scope.cwd, &pre_rewind).await?;
            if !kept {
                git::capture_checkpoint(&git::CaptureInput {
                    cwd: target.scope.cwd.clone(),
                    checkpoint_ref: pre_rewind.clone(),
                    previous_ref: None,
                    exclude_paths: excluded(target),
                })
                .await?;
            }
            snapshots.push((target, pre_rewind.clone()));
            // What this process knew of the folder no longer holds.
            guard(&state().repositories).remove(&target.scope.id);
            git::restore_checkpoint(
                &target.scope.cwd,
                &target.checkpoint_ref,
                false,
                &excluded(target),
            )
            .await
        };
        match step.await {
            Ok(true) => {}
            Ok(false) => {
                outcome = Err(failed(
                    target,
                    None,
                    "Checkpoint ref is unavailable.".into(),
                ));
                break;
            }
            Err(error) => {
                outcome = Err(from_git(target, error));
                break;
            }
        }
    }
    let mut unrecovered = HashSet::new();
    if outcome.is_err() {
        for (target, snapshot) in snapshots.iter().rev() {
            let cwd = &target.scope.cwd;
            let _lock = lock(cwd).await;
            let restored = git::restore_checkpoint(cwd, snapshot, false, &excluded(target)).await;
            if !matches!(restored, Ok(true)) {
                unrecovered.insert(snapshot.clone());
                eprintln!("A failed rewind left a folder partly restored ({cwd}, {snapshot})");
            }
        }
    }
    for (target, snapshot) in &snapshots {
        if unrecovered.contains(snapshot) {
            continue;
        }
        let cwd = &target.scope.cwd;
        let _lock = lock(cwd).await;
        let _ = git::delete_checkpoint_refs(cwd, std::slice::from_ref(snapshot)).await;
    }
    outcome
}

/// `StorageCleanup.cleanCheckpointRefs`: deleted threads' checkpoint refs, unless a fork still
/// shows their history or an effect of theirs is still pending. Ownership comes from tombstones,
/// never from absence here: another T3 home can own refs in the same repository.
pub async fn clean_checkpoint_refs(engine: &super::engine::Engine) {
    let rows = engine
        .read(|connection| {
            let mut statement = connection.prepare(
                "WITH RECURSIVE retained_checkpoint_threads(thread_id) AS (
                   SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL
                   UNION
                   SELECT json_extract(t.payload_json, '$.forkedFrom.threadId')
                   FROM orchestration_v2_projection_threads t
                   JOIN retained_checkpoint_threads retained ON retained.thread_id = t.thread_id
                   WHERE json_extract(t.payload_json, '$.forkedFrom.type') = 'run'
                 )
                 SELECT t.thread_id, json_extract(t.payload_json, '$.worktreePath'),
                   p.workspace_root, s.scope_id, json_extract(s.payload_json, '$.cwd')
                 FROM orchestration_v2_projection_threads t
                 LEFT JOIN projection_projects p ON p.project_id = t.project_id
                 LEFT JOIN orchestration_v2_projection_checkpoint_scopes s ON s.thread_id = t.thread_id
                 WHERE t.deleted_at IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM retained_checkpoint_threads WHERE thread_id = t.thread_id)
                   AND NOT EXISTS (
                     SELECT 1 FROM orchestration_v2_effect_outbox e
                     WHERE e.thread_id = t.thread_id AND e.status IN ('pending', 'running')
                   )",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(cause) => {
            eprintln!("checkpoint ref cleanup failed: {cause}");
            return;
        }
    };
    let mut targets: Vec<(String, Vec<String>)> = Vec::new();
    for (thread_id, worktree_path, workspace_root, scope_id, cwd) in rows {
        let mut prefixes = vec![format!(
            "refs/t3/checkpoints/{}/turn/",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(thread_id.as_bytes())
        )];
        if let Some(scope_id) = &scope_id {
            let first = ordinal_ref(scope_id, 0);
            prefixes.push(first[..first.len() - 1].to_owned());
        }
        // A worktree may already be gone; its refs live in the shared repository.
        for cwd in [cwd, worktree_path, workspace_root].into_iter().flatten() {
            let key =
                std::path::absolute(&cwd).map_or(cwd, |path| path.to_string_lossy().into_owned());
            match targets.iter_mut().find(|(existing, _)| *existing == key) {
                Some((_, owned)) => {
                    for prefix in &prefixes {
                        if !owned.contains(prefix) {
                            owned.push(prefix.clone());
                        }
                    }
                }
                None => targets.push((key, prefixes.clone())),
            }
        }
    }
    let mut repositories: Vec<(std::path::PathBuf, String, Vec<String>)> = Vec::new();
    for (cwd, prefixes) in targets {
        if !std::path::Path::new(&cwd).exists() {
            continue;
        }
        let Ok(Some(common_dir)) = git::git_common_dir(&cwd).await else {
            continue;
        };
        let Ok(common_dir) = std::fs::canonicalize(&common_dir) else {
            continue;
        };
        match repositories
            .iter_mut()
            .find(|(dir, _, _)| *dir == common_dir)
        {
            Some((_, _, owned)) => {
                for prefix in prefixes {
                    if !owned.contains(&prefix) {
                        owned.push(prefix);
                    }
                }
            }
            None => repositories.push((common_dir, cwd, prefixes)),
        }
    }
    for (_, cwd, prefixes) in repositories {
        let _lock = lock(&cwd).await;
        match git::delete_owned_checkpoint_refs(&cwd, &prefixes).await {
            Ok(0) => {}
            Ok(count) => eprintln!("storage cleanup removed checkpoint refs ({count})"),
            Err(cause) => eprintln!("checkpoint ref cleanup failed: {cause}"),
        }
    }
}

/// `deleteStaleRefs`: the refs of checkpoints a rewind discarded.
pub async fn delete_stale_refs(cwd: &str, refs: &[String]) -> Result<(), String> {
    let _lock = lock(cwd).await;
    git::delete_checkpoint_refs(cwd, refs)
        .await
        .map_err(|error| error.to_string())
}

/// `discardRepositorySnapshots`: drops the snapshots the thread's repositories took at these run
/// ordinals. A rollback reuses the ordinals, and one left behind would pass for a later turn's
/// baseline. Most have no checkpoint record, so they are found by ordinal.
pub async fn discard_repository_snapshots(
    engine: &super::engine::Engine,
    root_scope: &Value,
    reach: &Reach,
    ordinals: &[i64],
) {
    if ordinals.is_empty() {
        return;
    }
    let repositories = repository_scopes_if_readable(engine, root_scope, reach)
        .await
        .unwrap_or_default();
    let mut deletions = Vec::with_capacity(repositories.len());
    for scope in &repositories {
        let scope = Scope::from_payload(scope);
        let refs: Vec<String> = ordinals
            .iter()
            .map(|ordinal| ordinal_ref(&scope.id, *ordinal))
            .collect();
        deletions.push(async move {
            let _lock = lock(&scope.cwd).await;
            guard(&state().repositories).remove(&scope.id);
            if let Err(cause) = git::delete_checkpoint_refs(&scope.cwd, &refs).await {
                eprintln!(
                    "orchestration V2 stale repository snapshots kept (scope {}): {cause}",
                    scope.id
                );
            }
        });
    }
    futures_util::stream::iter(deletions)
        .buffer_unordered(REPOSITORY_CONCURRENCY)
        .collect::<Vec<()>>()
        .await;
}

// ---------------------------------------------------------------------------------------------
// Turn diffs

/// `CheckpointDiffQuery` errors, with the message their getter derives.
#[derive(Debug)]
pub struct DiffError {
    pub tag: String,
    pub message: String,
    pub fields: Value,
    /// The error this one wraps, as its defect.
    pub cause: Option<Value>,
}

struct DiffContext {
    runs: Vec<Value>,
    checkpoints: Vec<Value>,
    scopes: Vec<Value>,
}

fn load_diff_context(
    connection: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Option<DiffContext>> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id = ?1)",
        [thread_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let payloads = |sql: &str| -> rusqlite::Result<Vec<Value>> {
        let mut statement = connection.prepare(sql)?;
        let rows = statement.query_map([thread_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(value) = parse_payload(&row?) {
                out.push(value);
            }
        }
        Ok(out)
    };
    Ok(Some(DiffContext {
        runs: payloads(
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1 ORDER BY ordinal ASC",
        )?,
        checkpoints: payloads(
            "SELECT payload_json FROM orchestration_v2_projection_checkpoints WHERE thread_id = ?1 ORDER BY scope_id ASC, ordinal_within_scope ASC",
        )?,
        scopes: payloads(
            "SELECT payload_json FROM orchestration_v2_projection_checkpoint_scopes WHERE thread_id = ?1 ORDER BY ordinal_within_parent ASC, scope_id ASC",
        )?,
    }))
}

fn batch_file_paths(files: &[FileSummary]) -> Vec<Vec<String>> {
    let mut batches = Vec::new();
    let mut batch: Vec<String> = Vec::new();
    let mut length = 0usize;
    for file in files {
        let paths: Vec<String> = match &file.previous_path {
            Some(previous) => vec![previous.clone(), file.path.clone()],
            None => vec![file.path.clone()],
        };
        let size: usize = paths.iter().map(|p| p.encode_utf16().count() + 16).sum();
        if !batch.is_empty() && length + size > MAX_PATHSPEC_CHARS {
            batches.push(std::mem::take(&mut batch));
            length = 0;
        }
        batch.extend(paths);
        length += size;
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

/// `patchBetween`: the retained paths' patch, capped at `max_bytes` with the truncation marker.
async fn patch_between(base: &git::DiffInput, max_bytes: usize) -> Result<String, git::Error> {
    // What a pull or rebase brought in is not the turn's work. None keeps every changed file.
    let authored = git::list_authored_paths(&base.cwd, &base.from_ref, &base.to_ref, None)
        .await
        .ok()
        .flatten();
    let retained = match authored {
        None => None,
        Some(authored) => {
            let files = git::diff_checkpoints(&git::DiffInput {
                numstat: true,
                ..base.clone()
            })
            .await
            .map(|diff| parse_numstat(&diff.text))
            .unwrap_or_default();
            let kept: Vec<FileSummary> = files
                .iter()
                .filter(|file| !is_git_import(file, Some(&authored)))
                .cloned()
                .collect();
            (kept.len() != files.len()).then_some(kept)
        }
    };
    let batches: Vec<Option<Vec<String>>> = match retained {
        None => vec![None],
        Some(files) => batch_file_paths(&files).into_iter().map(Some).collect(),
    };
    let mut diff = String::new();
    let mut remaining = max_bytes;
    for file_paths in batches {
        let raw = git::diff_checkpoints(&git::DiffInput {
            file_paths: file_paths.clone(),
            max_output_bytes: Some(remaining + 1),
            ..base.clone()
        })
        .await?;
        let patch = crate::review::numstat::collapse_binary_format_patches(&raw.text);
        diff.push_str(&patch);
        if raw.text.len() > remaining || raw.truncated {
            // Reserve marker space only on overflow, which may trim an earlier batch.
            let keep = max_bytes.saturating_sub(TRUNCATED_MARKER.len());
            let mut cut = diff.as_bytes()[..keep.min(diff.len())].to_vec();
            if let Err(error) = std::str::from_utf8(&cut) {
                cut.truncate(error.valid_up_to());
            }
            diff = String::from_utf8(cut).unwrap_or_default();
            diff.push_str(TRUNCATED_MARKER);
            break;
        }
        remaining = remaining.saturating_sub(patch.len());
    }
    Ok(diff)
}

/// `repositoryDiffRange`: a repository's checkpoints for a turn range. Only turns that changed it are
/// recorded, each with the baseline before it, so the range runs from its first record to its last
/// turn checkpoint inside the range.
fn repository_range<'a>(
    checkpoints: &'a [Value],
    scope_id: &str,
    from: i64,
    to: i64,
) -> Option<(&'a str, &'a str)> {
    let ordinal = |checkpoint: &Value| checkpoint["ordinalWithinScope"].as_i64().unwrap_or(0);
    let mut ready: Vec<&Value> = checkpoints
        .iter()
        .filter(|checkpoint| {
            str_field(checkpoint, "scopeId") == Some(scope_id)
                && checkpoint["status"] == "ready"
                && (from..=to).contains(&ordinal(checkpoint))
        })
        .collect();
    ready.sort_by_key(|checkpoint| ordinal(checkpoint));
    let first = ready.first()?;
    let last = ready
        .iter()
        .rfind(|checkpoint| !checkpoint["runId"].is_null())?;
    (first["id"] != last["id"])
        .then(|| Some((str_field(first, "ref")?, str_field(last, "ref")?)))
        .flatten()
}

/// The nested folders a diff up to turn `to` leaves out; `None` for a thread without repositories.
fn diff_exclusions(
    context: &DiffContext,
    to_scope: &Value,
    to: i64,
) -> Option<HashMap<String, Vec<String>>> {
    let repositories: Vec<&Value> = context
        .scopes
        .iter()
        .filter(|scope| scope["repositoryPath"].is_string())
        .collect();
    if repositories.is_empty() {
        return None;
    }
    // A folder that became a repository after the range still belongs to the thread's patch.
    let recorded = repositories.into_iter().filter(|scope| {
        context.checkpoints.iter().any(|checkpoint| {
            checkpoint["scopeId"] == scope["id"]
                && !checkpoint["runId"].is_null()
                && checkpoint["ordinalWithinScope"]
                    .as_i64()
                    .is_some_and(|ordinal| ordinal <= to)
        })
    });
    Some(nested_paths(std::iter::once(to_scope).chain(recorded)))
}

async fn changed_comparison(
    scope: Value,
    comparison: git::DiffInput,
) -> Option<(Value, git::DiffInput)> {
    let numstat = git::diff_checkpoints(&git::DiffInput {
        numstat: true,
        ..comparison.clone()
    })
    .await;
    match numstat {
        Ok(numstat) => (!numstat.text.is_empty()).then_some((scope, comparison)),
        Err(cause) => {
            eprintln!(
                "checkpoint repository diff unavailable ({}): {cause}",
                comparison.cwd
            );
            None
        }
    }
}

/// `repositoryDiffs`: most tracked repositories are untouched in a turn, so a numstat finds the few
/// that changed before any patch is built. Those patches share what the thread's own patch left.
async fn repository_diffs(
    context: &DiffContext,
    thread_cwd: &str,
    range: (i64, i64),
    ignore_whitespace: bool,
    nested: &HashMap<String, Vec<String>>,
    max_bytes: usize,
) -> Vec<Value> {
    let mut comparisons = Vec::new();
    for scope in context
        .scopes
        .iter()
        .filter(|s| s["repositoryPath"].is_string())
    {
        let id = str_field(scope, "id").unwrap_or_default();
        let Some((from, to)) = repository_range(&context.checkpoints, id, range.0, range.1) else {
            continue;
        };
        let comparison = git::DiffInput {
            cwd: str_field(scope, "cwd").unwrap_or_default().to_owned(),
            from_ref: from.to_owned(),
            to_ref: to.to_owned(),
            ignore_whitespace,
            exclude_paths: nested.get(id).cloned().unwrap_or_default(),
            ..git::DiffInput::default()
        };
        comparisons.push(changed_comparison(scope.clone(), comparison));
    }
    let changed: Vec<_> = futures_util::stream::iter(comparisons)
        .buffered(REPOSITORY_CONCURRENCY)
        .collect()
        .await;
    let mut remaining = max_bytes;
    let mut repositories = Vec::new();
    for (scope, comparison) in changed.into_iter().flatten() {
        let diff = match patch_between(&comparison, remaining).await {
            Ok(diff) if diff.is_empty() => continue,
            Ok(diff) => diff,
            Err(cause) => {
                eprintln!(
                    "checkpoint repository diff unavailable ({}): {cause}",
                    comparison.cwd
                );
                continue;
            }
        };
        remaining = remaining.saturating_sub(diff.len());
        let name = str_field(&scope, "label")
            .map_or_else(|| paths::basename(&comparison.cwd), str::to_owned);
        repositories.push(json!({
            "name": name,
            "repositoryPath": scope["repositoryPath"],
            "relativePath": paths::relative(thread_cwd, &comparison.cwd),
            "diff": diff,
        }));
    }
    repositories
}

fn turn_diff_result(thread_id: &str, from: i64, to: i64, diff: &str) -> Value {
    json!({
        "threadId": thread_id,
        "fromTurnCount": from,
        "toTurnCount": to,
        "diff": diff,
    })
}

fn diff_error(operation: &str, tag: &'static str, message: String, mut fields: Value) -> DiffError {
    fields["operation"] = json!(operation);
    DiffError {
        tag: tag.to_owned(),
        message,
        fields,
        cause: None,
    }
}

/// `CheckpointDiffQuery.getTurnDiff`: the patch between two turns' checkpoints.
#[allow(clippy::too_many_lines)]
pub async fn get_turn_diff(
    engine: &super::engine::Engine,
    operation: &str,
    thread_id: &str,
    from: i64,
    to: i64,
    ignore_whitespace: bool,
) -> Result<Value, DiffError> {
    if from == to {
        return Ok(turn_diff_result(thread_id, from, to, ""));
    }
    let owned = thread_id.to_owned();
    let context = engine
        .read(move |connection| load_diff_context(connection, &owned))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            let mut error = diff_error(
                operation,
                "CheckpointThreadNotFoundError",
                format!(
                    "Checkpoint invariant violation in {operation}: Thread '{thread_id}' not found."
                ),
                json!({"threadId": thread_id}),
            );
            error.cause = Some(json!({
                "name": "OrchestratorProjectionError",
                "message": format!("Failed to load orchestration projection for thread {thread_id}."),
                "cause": {
                    "name": "ProjectionStoreThreadNotFoundError",
                    "message": format!("No orchestration projection exists for thread {thread_id}."),
                },
            }));
            error
        })?;
    let turn_runs: HashSet<&str> = context
        .runs
        .iter()
        .filter(|run| {
            matches!(
                str_field(run, "status"),
                Some("completed" | "interrupted" | "cancelled")
            )
        })
        .filter_map(|run| str_field(run, "id"))
        .collect();
    let turn_checkpoints: Vec<&Value> = context
        .checkpoints
        .iter()
        .filter(|c| {
            matches!(str_field(c, "status"), Some("ready" | "missing"))
                && !c["appRunOrdinal"].is_null()
                && str_field(c, "runId").is_some_and(|run| turn_runs.contains(run))
        })
        .collect();
    let max_turn = turn_checkpoints
        .iter()
        .filter_map(|c| c["appRunOrdinal"].as_i64())
        .max()
        .unwrap_or(0)
        .max(0);
    if to > max_turn {
        return Err(diff_error(
            operation,
            "CheckpointTurnRangeUnavailableError",
            format!(
                "Checkpoint unavailable for thread {thread_id} turn {to}: Turn diff range exceeds current turn count: requested {to}, current {max_turn}."
            ),
            json!({"threadId": thread_id, "requestedTurnCount": to, "availableTurnCount": max_turn}),
        ));
    }
    let ref_unavailable = |turn: i64, which: &str| {
        diff_error(
            operation,
            "CheckpointRefUnavailableError",
            format!(
                "Checkpoint unavailable for thread {thread_id} turn {turn}: Checkpoint ref is unavailable for turn {turn}."
            ),
            json!({"threadId": thread_id, "turnCount": turn, "checkpoint": which}),
        )
    };
    let Some(to_checkpoint) = turn_checkpoints
        .iter()
        .find(|c| c["appRunOrdinal"].as_i64() == Some(to))
    else {
        return Err(ref_unavailable(to, "to"));
    };
    let to_scope_id = str_field(to_checkpoint, "scopeId").unwrap_or_default();
    let Some(to_scope) = context
        .scopes
        .iter()
        .find(|s| str_field(s, "id") == Some(to_scope_id))
    else {
        let diff = if operation.ends_with("getTurnDiff") {
            "turn diff"
        } else {
            "full thread diff"
        };
        return Err(diff_error(
            operation,
            "CheckpointWorkspacePathMissingError",
            format!(
                "Checkpoint invariant violation in {operation}: Workspace path missing for thread '{thread_id}' when computing {diff}."
            ),
            json!({"threadId": thread_id}),
        ));
    };
    let nested = diff_exclusions(&context, to_scope, to);
    let thread_cwd = str_field(to_scope, "cwd").unwrap_or_default();
    if str_field(to_checkpoint, "status") == Some("missing") {
        let mut result = turn_diff_result(thread_id, from, to, "");
        if let Some(nested) = &nested {
            result["repositories"] = Value::Array(
                repository_diffs(
                    &context,
                    thread_cwd,
                    (from, to),
                    ignore_whitespace,
                    nested,
                    git::DIFF_MAX_OUTPUT_BYTES,
                )
                .await,
            );
        }
        return Ok(result);
    }
    let to_ordinal = to_checkpoint["ordinalWithinScope"].as_i64().unwrap_or(0);
    let parent = (from == to - 1)
        .then(|| {
            context.checkpoints.iter().find(|c| {
                str_field(c, "status") == Some("ready")
                    && str_field(c, "scopeId") == Some(to_scope_id)
                    && c["ordinalWithinScope"].as_i64() == Some(to_ordinal - 1)
            })
        })
        .flatten();
    let from_ref = if from == 0 {
        context
            .scopes
            .iter()
            .find(|s| str_field(s, "kind") == Some("root_run"))
            .and_then(|s| str_field(s, "id"))
            .map(|id| ordinal_ref(id, 0))
    } else {
        parent
            .or_else(|| {
                turn_checkpoints
                    .iter()
                    .find(|c| {
                        str_field(c, "status") == Some("ready")
                            && c["appRunOrdinal"].as_i64() == Some(from)
                    })
                    .copied()
            })
            .and_then(|c| str_field(c, "ref"))
            .map(str::to_owned)
    };
    let Some(from_ref) = from_ref else {
        return Err(ref_unavailable(from, "from"));
    };
    let base = git::DiffInput {
        cwd: thread_cwd.to_owned(),
        from_ref,
        to_ref: str_field(to_checkpoint, "ref")
            .unwrap_or_default()
            .to_owned(),
        ignore_whitespace,
        exclude_paths: nested
            .as_ref()
            .and_then(|nested| nested.get(to_scope_id).cloned())
            .unwrap_or_default(),
        ..git::DiffInput::default()
    };
    let diff = patch_between(&base, git::DIFF_MAX_OUTPUT_BYTES)
        .await
        .map_err(|error| DiffError {
            cause: None,
            tag: error.tag().to_owned(),
            message: error.to_string(),
            fields: match &error {
                git::Error::Vcs(vcs) => vcs.fields.clone(),
                git::Error::Unsupported(detail) => {
                    json!({"_tag": "VcsUnsupportedOperationError", "detail": detail})
                }
            },
        })?;
    let mut result = turn_diff_result(thread_id, from, to, &diff);
    if let Some(nested) = &nested {
        let left = git::DIFF_MAX_OUTPUT_BYTES.saturating_sub(diff.len());
        result["repositories"] = Value::Array(
            repository_diffs(
                &context,
                thread_cwd,
                (from, to),
                ignore_whitespace,
                nested,
                left,
            )
            .await,
        );
    }
    Ok(result)
}

impl DiffError {
    /// The error as the `cause` defect of the RPC failure that wraps it.
    pub fn defect(&self) -> Value {
        let mut defect = json!({"name": self.tag, "message": self.message});
        if let Some(cause) = &self.cause {
            defect["cause"] = cause.clone();
        }
        defect
    }
}

/// `CheckpointDiffQuery.getFullThreadDiff`: every turn up to `to`, from the thread's start.
pub async fn get_full_thread_diff(
    engine: &super::engine::Engine,
    thread_id: &str,
    to: i64,
    ignore_whitespace: bool,
) -> Result<Value, DiffError> {
    if to == 0 {
        return Ok(turn_diff_result(thread_id, 0, 0, ""));
    }
    get_turn_diff(
        engine,
        "CheckpointDiffQuery.getTurnDiff",
        thread_id,
        0,
        to,
        ignore_whitespace,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_refs_match_t3s_digest() {
        // The ref Node wrote for this scope in the checkpoint parity run.
        assert_eq!(
            ordinal_ref("checkpoint-scope:thread:thread-cp-1:name:root", 1),
            "refs/t3/orchestration-v2/checkpoints/ZDI2NGNiN2MyMDU2NzEyYWZmYzhjMzEwMWU2YTg5YTA/ordinal/1"
        );
    }

    #[test]
    fn numstat_reads_renames_and_binary_files() {
        let files = parse_numstat("3\t1\tb.txt\0-\t-\timg.png\x002\t0\t\0old.txt\0new.txt\0");
        let summary: Vec<_> = files
            .iter()
            .map(|f| {
                (
                    f.path.as_str(),
                    f.previous_path.as_deref(),
                    f.additions,
                    f.deletions,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("b.txt", None, 3, 1),
                ("img.png", None, 0, 0),
                ("new.txt", Some("old.txt"), 2, 0),
            ]
        );
    }
}
