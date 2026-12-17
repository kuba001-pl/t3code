//! `WorktreeSetupTracker` (`apps/server/src/project/WorktreeSetupTracker.ts`): the latest setup
//! snapshot per thread while a worktree thread's folder is prepared. Launch code publishes
//! snapshots and registers a cancel hook; clients follow them with `subscribeWorktreeSetup`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

pub type CancelHook = Box<dyn FnOnce() + Send>;
type Shared = (Mutex<Tracker>, broadcast::Sender<(String, Value)>);

#[derive(Default)]
struct Tracker {
    latest: HashMap<String, Value>,
    cancels: HashMap<String, CancelHook>,
    /// Sequences keep increasing across setups so subscribers accept the next setup's first
    /// snapshot; retention resets them.
    sequences: HashMap<String, i64>,
}

fn tracker() -> &'static Shared {
    static TRACKER: OnceLock<Shared> = OnceLock::new();
    TRACKER.get_or_init(|| (Mutex::default(), broadcast::channel(256).0))
}

fn lock() -> std::sync::MutexGuard<'static, Tracker> {
    tracker()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Publishes a thread's setup snapshot (`WorktreeSetupSnapshot`), with an optional cancel hook
/// while it runs.
pub fn publish(thread_id: &str, snapshot: Value, cancel: Option<CancelHook>) {
    let running = snapshot["phase"] == "running";
    {
        let mut state = lock();
        state.latest.insert(thread_id.to_owned(), snapshot.clone());
        if let Some(cancel) = cancel {
            state.cancels.insert(thread_id.to_owned(), cancel);
        } else if !running {
            state.cancels.remove(thread_id);
        }
    }
    let _ = tracker().1.send((thread_id.to_owned(), snapshot));
}

/// `markUncancellable`: a setup about to start its agent can no longer be cancelled.
pub fn mark_uncancellable(thread_id: &str) {
    lock().cancels.remove(thread_id);
}

#[derive(Default)]
struct Holds {
    held: HashMap<String, (usize, tokio::sync::watch::Sender<bool>)>,
    failures: HashMap<String, String>,
}

fn holds() -> std::sync::MutexGuard<'static, Holds> {
    static HOLDS: OnceLock<Mutex<Holds>> = OnceLock::new();
    HOLDS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `holdWorkspace`: a launch preparing a thread's worktree with no run to queue behind; the
/// workspace is released when this drops.
pub struct WorkspaceHold(String);

pub fn hold_workspace(thread_id: &str) -> WorkspaceHold {
    let mut state = holds();
    state.failures.remove(thread_id);
    state
        .held
        .entry(thread_id.to_owned())
        .or_insert_with(|| (0, tokio::sync::watch::channel(false).0))
        .0 += 1;
    WorkspaceHold(thread_id.to_owned())
}

impl Drop for WorkspaceHold {
    fn drop(&mut self) {
        let mut state = holds();
        let Some(hold) = state.held.get_mut(&self.0) else {
            return;
        };
        hold.0 -= 1;
        if hold.0 == 0
            && let Some((_, released)) = state.held.remove(&self.0)
        {
            let _ = released.send(true);
        }
    }
}

pub fn workspace_is_held(thread_id: &str) -> bool {
    holds().held.contains_key(thread_id)
}

/// `awaitWorkspaceRelease`.
pub async fn await_workspace_release(thread_id: &str) {
    let receiver = holds()
        .held
        .get(thread_id)
        .map(|(_, released)| released.subscribe());
    if let Some(mut receiver) = receiver {
        let _ = receiver.wait_for(|released| *released).await;
    }
}

/// `failWorkspace`: no run carries a run-less preparation's failure, so the thread keeps it.
pub fn fail_workspace(thread_id: &str, detail: &str) {
    holds()
        .failures
        .insert(thread_id.to_owned(), detail.to_owned());
}

pub fn workspace_failure(thread_id: &str) -> Option<String> {
    holds().failures.get(thread_id).cloned()
}

const DETAIL_MAX: usize = 200;
const TAIL_LINE_MAX: usize = 400;
const ERROR_MAX: usize = 1000;
const TAIL_LINES: usize = 4;
const FINISHED_RETENTION: std::time::Duration = std::time::Duration::from_secs(30);
const STAGE_ORDER: [&str; 5] = ["fetch", "checkout", "submodules", "setup-script", "agent"];

/// `clampText`: at most `max` UTF-16 units, ending in an ellipsis when cut.
fn clamp(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut units = 0;
    for c in text.chars() {
        if units + c.len_utf16() > max - 1 {
            break;
        }
        units += c.len_utf16();
        out.push(c);
    }
    out.push('…');
    out
}

fn with_stage(snapshot: &mut Value, id: &str, change: impl FnOnce(&mut Value)) {
    if let Some(stage) = snapshot["stages"]
        .as_array_mut()
        .and_then(|stages| stages.iter_mut().find(|stage| stage["id"] == id))
    {
        change(stage);
    }
}

/// One setup's snapshot, published on every change (`WorktreeSetupTracker`). Clones share it.
#[derive(Clone)]
pub struct Setup {
    thread_id: String,
    snapshot: std::sync::Arc<Mutex<Value>>,
}

impl Setup {
    /// `begin`: a running setup with these stages, cancellable through `cancel`.
    pub fn begin(
        thread_id: &str,
        branch: Option<&str>,
        base_ref: Option<&str>,
        stages: &[&str],
        cancel: CancelHook,
    ) -> Self {
        let sequence = {
            let mut state = lock();
            let next = state.sequences.get(thread_id).map_or(0, |last| last + 1);
            state.sequences.insert(thread_id.to_owned(), next);
            next
        };
        let ordered: Vec<Value> = STAGE_ORDER
            .into_iter()
            .filter(|id| stages.contains(id))
            .map(|id| {
                json!({"id": id, "status": "pending", "startedAt": null, "endedAt": null,
                    "percent": null, "detail": null, "tail": []})
            })
            .collect();
        let snapshot = json!({
            "threadId": thread_id,
            "phase": "running",
            "startedAt": crate::time::now_iso(),
            "endedAt": null,
            "branch": branch,
            "baseRef": base_ref,
            "worktreePath": null,
            "setupScript": null,
            "stages": ordered,
            "error": null,
            "sequence": sequence,
            "attemptId": uuid::Uuid::new_v4().to_string(),
        });
        publish(thread_id, snapshot.clone(), Some(cancel));
        Self {
            thread_id: thread_id.to_owned(),
            snapshot: std::sync::Arc::new(Mutex::new(snapshot)),
        }
    }

    /// `update`: changes the snapshot and publishes it with the next sequence.
    pub fn update(&self, change: impl FnOnce(&mut Value)) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut snapshot);
        let sequence = snapshot["sequence"].as_i64().unwrap_or_default() + 1;
        snapshot["sequence"] = json!(sequence);
        lock().sequences.insert(self.thread_id.clone(), sequence);
        publish(&self.thread_id, snapshot.clone(), None);
    }

    /// `stage`: sets a stage's percent or detail.
    pub fn stage(&self, id: &str, percent: Option<i64>, detail: Option<&str>) {
        self.update(|snapshot| {
            with_stage(snapshot, id, |stage| {
                if let Some(percent) = percent {
                    stage["percent"] = json!(percent);
                }
                if let Some(detail) = detail {
                    stage["detail"] = json!(clamp(detail, DETAIL_MAX));
                }
            });
        });
    }

    /// `stageStatus`: a stage's status, its start and end times, and optionally its detail.
    pub fn stage_status(&self, id: &str, status: &str, detail: Option<Option<&str>>) {
        let at = crate::time::now_iso();
        self.update(|snapshot| {
            with_stage(snapshot, id, |stage| {
                if stage["startedAt"].is_null() && status != "pending" {
                    stage["startedAt"] = json!(at);
                }
                if matches!(status, "running" | "pending") {
                    stage["endedAt"] = Value::Null;
                } else if stage["endedAt"].is_null() {
                    stage["endedAt"] = json!(at);
                }
                stage["status"] = json!(status);
                if let Some(detail) = detail {
                    stage["detail"] = json!(detail.map(|d| clamp(d, DETAIL_MAX)));
                }
            });
        });
    }

    /// `appendTail`: the last few output lines of a stage.
    pub fn append_tail(&self, id: &str, line: &str) {
        let line = clamp(line, TAIL_LINE_MAX);
        self.update(|snapshot| {
            with_stage(snapshot, id, |stage| {
                if let Some(tail) = stage["tail"].as_array_mut() {
                    tail.push(json!(line));
                    let excess = tail.len().saturating_sub(TAIL_LINES);
                    tail.drain(..excess);
                }
            });
        });
    }

    /// `finish`: the setup ends; running stages end with it, and the snapshot is dropped after
    /// a retention period.
    pub fn finish(&self, phase: &str, error: Option<&str>) {
        let at = crate::time::now_iso();
        let ended = match phase {
            "done" => "done",
            "cancelled" => "skipped",
            _ => "failed",
        };
        lock().cancels.remove(&self.thread_id);
        self.update(|snapshot| {
            snapshot["phase"] = json!(phase);
            snapshot["endedAt"] = json!(at);
            snapshot["error"] = json!(error.map(|e| clamp(e, ERROR_MAX)));
            for stage in snapshot["stages"].as_array_mut().into_iter().flatten() {
                if stage["status"] == "running" {
                    stage["status"] = json!(ended);
                    stage["endedAt"] = json!(at);
                }
            }
        });
        let thread_id = self.thread_id.clone();
        let attempt = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)["attemptId"]
            .clone();
        tokio::spawn(async move {
            tokio::time::sleep(FINISHED_RETENTION).await;
            let removed = {
                let mut state = lock();
                let current = state.latest.get(&thread_id).map(|s| s["attemptId"].clone());
                let ours = current == Some(attempt);
                if ours {
                    state.latest.remove(&thread_id);
                    state.sequences.remove(&thread_id);
                }
                ours
            };
            if removed {
                let _ = tracker().1.send((thread_id, Value::Null));
            }
        });
    }
}

/// `worktreeSetup.cancel`: whether a running setup was cancelled.
pub fn cancel(thread_id: &str) -> bool {
    let hook = lock().cancels.remove(thread_id);
    match hook {
        Some(hook) => {
            hook();
            true
        }
        None => false,
    }
}

/// `subscribeWorktreeSetup`: the current snapshot (or null), then each one published.
pub fn subscribe(thread_id: &str) -> mpsc::Receiver<Vec<Value>> {
    let mut updates = tracker().1.subscribe();
    let current = lock().latest.get(thread_id).cloned().unwrap_or(Value::Null);
    let (tx, rx) = mpsc::channel(16);
    let _ = tx.try_send(vec![current]);
    let thread_id = thread_id.to_owned();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = tx.closed() => break,
                update = updates.recv() => match update {
                    Ok((id, snapshot)) if id == thread_id => {
                        if tx.send(vec![snapshot]).await.is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let latest = lock().latest.get(&thread_id).cloned().unwrap_or(Value::Null);
                        if tx.send(vec![latest]).await.is_err() {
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
