//! `ProjectCloneTracker` (`apps/server/src/project/ProjectCloneTracker.ts`): `projectClone.start`
//! creates the project over an empty folder and clones into it in the background; clients follow
//! `subscribeProjectClones` and can cancel or retry.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use super::repository::{self, CloneOptions};
use crate::SharedState;
use crate::mcp::tools::project_write;
use crate::time::now_iso;

const DONE_RETENTION: Duration = Duration::from_secs(30);
// Git prints nothing while a transfer waits on the network, and the kernel can take 15+ minutes
// to give up on a dead connection; without this the banner keeps showing the last speed.
const STALL_AFTER: Duration = Duration::from_secs(20);
const DETAIL_MAX: usize = 200;
const ERROR_MAX: usize = 1000;

struct Input {
    clone_url: String,
    destination: String,
    protocol: String,
    subdirectory: Option<String>,
}

struct Tracked {
    snapshot: Value,
    /// The git half of the clone, aborted by Cancel.
    git: Option<tokio::task::AbortHandle>,
    /// The whole run, including the uninterruptible settling after git succeeds.
    run: Option<Arc<tokio::sync::Mutex<Option<JoinHandle<()>>>>>,
    input: Arc<Input>,
}

#[derive(Default)]
struct State {
    /// Insertion-ordered like a JS `Map`.
    clones: Vec<(String, Tracked)>,
    sequence: i64,
    retention: Vec<(String, tokio::task::AbortHandle)>,
}

impl State {
    fn get(&self, project_id: &str) -> Option<&Tracked> {
        self.clones
            .iter()
            .find(|(id, _)| id == project_id)
            .map(|(_, t)| t)
    }
    fn get_mut(&mut self, project_id: &str) -> Option<&mut Tracked> {
        self.clones
            .iter_mut()
            .find(|(id, _)| id == project_id)
            .map(|(_, t)| t)
    }
    fn remove(&mut self, project_id: &str) -> bool {
        let before = self.clones.len();
        self.clones.retain(|(id, _)| id != project_id);
        before != self.clones.len()
    }
    fn list(&self) -> Value {
        Value::Array(
            self.clones
                .iter()
                .map(|(_, t)| t.snapshot.clone())
                .collect(),
        )
    }
    fn clear_retention(&mut self, project_id: &str) {
        self.retention.retain(|(id, handle)| {
            if id == project_id {
                handle.abort();
            }
            id != project_id
        });
    }
}

type Shared = (Mutex<State>, broadcast::Sender<Value>);

fn tracker() -> &'static Shared {
    static TRACKER: OnceLock<Shared> = OnceLock::new();
    TRACKER.get_or_init(|| (Mutex::default(), broadcast::channel(64).0))
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    tracker()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Serializes start, cancel, retry and discard so retries cannot race clones.
fn action_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(Default::default)
}

fn publish() {
    let list = lock().list();
    let _ = tracker().1.send(list);
}

/// `modify`: changes a tracked snapshot, gives it the next sequence, publishes the list.
fn modify(project_id: &str, change: impl FnOnce(&mut Value)) -> Option<Value> {
    let snapshot = {
        let mut state = lock();
        state.sequence += 1;
        let sequence = state.sequence;
        let tracked = state.get_mut(project_id)?;
        change(&mut tracked.snapshot);
        tracked.snapshot["sequence"] = json!(sequence);
        tracked.snapshot.clone()
    };
    publish();
    Some(snapshot)
}

fn remove(project_id: &str) {
    lock().remove(project_id);
    publish();
}

/// `clampText`: at most `max` UTF-16 units, ending in an ellipsis when cut.
fn clamp_text(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_owned();
    }
    crate::vcs::writer::slice_whole_graphemes(text, max - 1) + "…"
}

fn schedule_removal(project_id: &str) {
    let id = project_id.to_owned();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(DONE_RETENTION).await;
        let mut state = lock();
        state.retention.retain(|(other, _)| *other != id);
        state.remove(&id);
        drop(state);
        publish();
    });
    let mut state = lock();
    state.clear_retention(project_id);
    state
        .retention
        .push((project_id.to_owned(), handle.abort_handle()));
}

fn finish(project_id: &str, phase: &str, error: Option<String>) {
    let ended_at = now_iso();
    modify(project_id, |snapshot| {
        snapshot["phase"] = json!(phase);
        snapshot["endedAt"] = json!(ended_at);
        if phase == "done" {
            snapshot["percent"] = json!(100);
        }
        snapshot["stalled"] = json!(false);
        snapshot["error"] = json!(error.map(|e| clamp_text(&e, ERROR_MAX)));
    });
    if phase == "done" {
        schedule_removal(project_id);
    }
}

fn record_progress(project_id: &str, update: &repository::Progress) {
    modify(project_id, |snapshot| {
        snapshot["stage"] = json!(update.stage);
        snapshot["percent"] = json!(update.percent);
        snapshot["detail"] = json!(update.detail.as_deref().map(|d| clamp_text(d, DETAIL_MAX)));
        snapshot["stalled"] = json!(false);
    });
}

/// `ProjectService.finishClone`: the project moves to the cloned subfolder when it exists.
async fn finish_clone(state: &SharedState, project_id: &str, input: &Input) {
    let nested = input
        .subdirectory
        .as_deref()
        .map(|sub| crate::workspace::paths::join(&[&input.destination, sub]));
    let workspace_root = match nested {
        Some(nested)
            if crate::workspace::paths::is_within_root(&nested, &input.destination)
                && std::path::Path::new(&nested).is_dir() =>
        {
            nested
        }
        _ => input.destination.clone(),
    };
    super::enrichment::refresh(&workspace_root).await;
    let update = Map::from_iter([
        (
            "commandId".to_owned(),
            json!(format!("project-clone-done:{project_id}")),
        ),
        ("projectId".to_owned(), json!(project_id)),
        ("workspaceRoot".to_owned(), json!(workspace_root)),
    ]);
    if let Err(failure) = project_write::update_project(state, &update).await {
        eprintln!(
            "[project-clone] finishing cloned project {project_id} failed: {}",
            failure.message()
        );
        return;
    }
    // The folder was empty when the project was created, so what is held says "no repository"
    // and clients cannot group it yet.
    super::enrichment::invalidate(&workspace_root);
    super::enrichment::available(&workspace_root);
}

/// `runClone`: git (abortable), then the settling that a late Cancel waits for.
fn launch(state: &SharedState, project_id: &str) {
    let Some(input) = lock().get(project_id).map(|t| t.input.clone()) else {
        return;
    };
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
    let request = json!({
        "remoteUrl": input.clone_url,
        "destinationPath": input.destination,
        "protocol": input.protocol,
    });
    let git_state = state.clone();
    let git = tokio::spawn(async move {
        let options = CloneOptions {
            progress: Some(progress_tx),
            no_deadline: true,
        };
        repository::clone_repository(&git_state, &request, &options).await
    });
    let git_abort = git.abort_handle();
    let id = project_id.to_owned();
    let settle_state = state.clone();
    let run = tokio::spawn(async move {
        let watch_id = id.clone();
        let stalled = Arc::new(AtomicBool::new(false));
        let stall_flag = stalled.clone();
        let watcher = tokio::spawn(async move {
            loop {
                match tokio::time::timeout(STALL_AFTER, progress_rx.recv()).await {
                    Ok(Some(update)) => {
                        stall_flag.store(false, Ordering::Relaxed);
                        record_progress(&watch_id, &update);
                    }
                    Ok(None) => break,
                    Err(_) if !stall_flag.swap(true, Ordering::Relaxed) => {
                        modify(&watch_id, |snapshot| snapshot["stalled"] = json!(true));
                    }
                    Err(_) => {}
                }
            }
        });
        let outcome = git.await;
        watcher.abort();
        match outcome {
            Err(join) if join.is_cancelled() => finish(&id, "cancelled", None),
            Err(_) => finish(
                &id,
                "failed",
                Some("The repository could not be cloned.".into()),
            ),
            Ok(Err(error)) => {
                let detail = error["detail"].as_str().unwrap_or_default().to_owned();
                finish(&id, "failed", Some(detail));
            }
            Ok(Ok(_)) => {
                // The post-clone hook settles the project's folder before "done" is published.
                finish_clone(&settle_state, &id, &input).await;
                finish(&id, "done", None);
            }
        }
    });
    let mut state = lock();
    if let Some(tracked) = state.get_mut(project_id) {
        tracked.git = Some(git_abort);
        tracked.run = Some(Arc::new(tokio::sync::Mutex::new(Some(run))));
    }
}

fn already_in_progress(provider: &str) -> Value {
    json!({
        "_tag": "SourceControlRepositoryError",
        "provider": provider,
        "operation": "cloneRepository",
        "detail": "A clone into this destination is already in progress.",
    })
}

/// The project that already owns `root`, other than `project_id`.
async fn workspace_owner(state: &SharedState, project_id: &str, root: &str) -> Option<String> {
    let (project_id, root) = (project_id.to_owned(), root.to_owned());
    state
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            connection
                .query_row(
                    "SELECT project_id FROM projection_projects
                     WHERE workspace_root = ?1 AND deleted_at IS NULL AND project_id <> ?2",
                    [&root, &project_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
}

/// `moveClaim`: the claim continues under the project that already owns the folder.
fn move_claim(from: &str, to: &str) -> bool {
    let mut state = lock();
    if state.get(to).is_some() {
        return false;
    }
    let Some(index) = state.clones.iter().position(|(id, _)| id == from) else {
        return false;
    };
    let (_, mut claim) = state.clones.remove(index);
    claim.snapshot["projectId"] = json!(to);
    state.clones.push((to.to_owned(), claim));
    true
}

/// `projectClone.start`.
pub async fn start(state: &SharedState, input: &Value) -> Result<Value, Value> {
    let _guard = action_lock().lock().await;
    let provider = input["provider"].as_str().unwrap_or("unknown").to_owned();
    let prepared = repository::prepare_clone(state, input).await?;
    let project_id = input["projectId"].as_str().unwrap_or_default().to_owned();
    let superseded = {
        let mut guard = lock();
        guard.sequence += 1;
        let sequence = guard.sequence;
        let overlapping: Vec<String> = guard
            .clones
            .iter()
            .filter(|(id, t)| *id == project_id || t.input.destination == prepared.destination)
            .map(|(id, _)| id.clone())
            .collect();
        // Only a running clone owns its destination; a failed or cancelled one left nothing.
        let running = overlapping.iter().any(|id| {
            guard
                .get(id)
                .is_some_and(|t| t.snapshot["phase"] == "running")
        });
        if running {
            None
        } else {
            for stale in &overlapping {
                guard.remove(stale);
            }
            let snapshot = json!({
                "projectId": project_id,
                "remoteUrl": prepared.remote_url,
                "destinationPath": prepared.destination,
                "repository": prepared.repository,
                "phase": "running",
                "stage": "connecting",
                "percent": null,
                "detail": null,
                "stalled": false,
                "error": null,
                "startedAt": now_iso(),
                "endedAt": null,
                "sequence": sequence,
            });
            guard.clones.push((
                project_id.clone(),
                Tracked {
                    snapshot,
                    git: None,
                    run: None,
                    input: Arc::new(Input {
                        clone_url: prepared.clone_url.clone(),
                        destination: prepared.destination.clone(),
                        protocol: input["protocol"].as_str().unwrap_or("auto").to_owned(),
                        subdirectory: input["subdirectory"].as_str().map(str::to_owned),
                    }),
                },
            ));
            Some(overlapping)
        }
    };
    let Some(superseded) = superseded else {
        return Err(already_in_progress(&provider));
    };
    // A superseded done entry's pending removal would otherwise delete the new claim.
    {
        let mut guard = lock();
        for stale in &superseded {
            guard.clear_retention(stale);
        }
        guard.clear_retention(&project_id);
    }
    // Registered before creation so racing thread.create and project.delete see the clone.
    let create = Map::from_iter([
        (
            "commandId".to_owned(),
            json!(format!("project-clone-create:{project_id}")),
        ),
        ("projectId".to_owned(), json!(project_id)),
        ("title".to_owned(), input["title"].clone()),
        ("workspaceRoot".to_owned(), json!(prepared.destination)),
        ("createWorkspaceRootIfMissing".to_owned(), json!(true)),
    ]);
    let owner = match project_write::create_project(state, &create).await {
        Ok(_) => project_id.clone(),
        Err(failure) => {
            // A failed clone's project still owns its empty folder after a restart forgets the
            // clone; clone for that project instead.
            match workspace_owner(state, &project_id, &prepared.destination).await {
                Some(owner) if move_claim(&project_id, &owner) => owner,
                Some(_) => {
                    remove(&project_id);
                    return Err(already_in_progress(&provider));
                }
                None => {
                    remove(&project_id);
                    let mut error = json!({
                        "_tag": "OrchestrationDispatchCommandError",
                        "message": "Failed to create clone project.",
                    });
                    error["cause"] = failure.cause(&project_id).unwrap_or_else(
                        || json!({"name": "ProjectOperationError", "message": failure.message()}),
                    );
                    return Err(error);
                }
            }
        }
    };
    publish();
    launch(state, &owner);
    Ok(json!({
        "projectId": owner,
        "cwd": prepared.destination,
        "remoteUrl": prepared.remote_url,
        "repository": prepared.repository,
    }))
}

fn get(project_id: &str) -> Option<Value> {
    lock().get(project_id).map(|t| t.snapshot.clone())
}

/// Aborts git and waits for the run to record its outcome.
async fn interrupt(project_id: &str) {
    let (git, run) = {
        let state = lock();
        let Some(tracked) = state.get(project_id) else {
            return;
        };
        (tracked.git.clone(), tracked.run.clone())
    };
    if let Some(git) = git {
        git.abort();
    }
    if let Some(run) = run
        && let Some(handle) = run.lock().await.take()
    {
        let _ = handle.await;
    }
}

/// `projectClone.cancel`: interrupts a running clone and deletes the partial checkout.
pub async fn cancel(project_id: &str) -> bool {
    let _guard = action_lock().lock().await;
    let destination = {
        let state = lock();
        match state.get(project_id) {
            Some(t) if t.snapshot["phase"] == "running" && t.run.is_some() => {
                t.input.destination.clone()
            }
            _ => return false,
        }
    };
    interrupt(project_id).await;
    let after = get(project_id);
    if after.as_ref().is_some_and(|s| s["phase"] == "done") {
        return true;
    }
    if after.as_ref().is_some_and(|s| s["phase"] == "running") {
        finish(project_id, "cancelled", None);
    }
    let _ = repository::discard_clone(&destination).await;
    true
}

/// `projectClone.retry`: a failed or cancelled clone starts again from an empty folder.
pub async fn retry(state: &SharedState, project_id: &str) -> Result<bool, Value> {
    let _guard = action_lock().lock().await;
    let destination = {
        let guard = lock();
        match guard.get(project_id) {
            Some(t) if t.snapshot["phase"] == "failed" || t.snapshot["phase"] == "cancelled" => {
                t.input.destination.clone()
            }
            _ => return Ok(false),
        }
    };
    repository::discard_clone(&destination).await?;
    let started_at = now_iso();
    modify(project_id, |snapshot| {
        snapshot["phase"] = json!("running");
        snapshot["stage"] = json!("connecting");
        snapshot["percent"] = Value::Null;
        snapshot["detail"] = Value::Null;
        snapshot["stalled"] = json!(false);
        snapshot["error"] = Value::Null;
        snapshot["startedAt"] = json!(started_at);
        snapshot["endedAt"] = Value::Null;
    });
    launch(state, project_id);
    Ok(true)
}

/// `discard`: a deleted project's clone stops, and an unfinished checkout is removed.
pub async fn discard(project_id: &str) {
    let _guard = action_lock().lock().await;
    let Some(destination) = lock().get(project_id).map(|t| t.input.destination.clone()) else {
        return;
    };
    interrupt(project_id).await;
    // Git may have finished while the interrupt landed; a complete checkout is the user's.
    if get(project_id).is_none_or(|s| s["phase"] != "done") {
        let _ = repository::discard_clone(&destination).await;
    }
    lock().clear_retention(project_id);
    remove(project_id);
}

/// `rejectCommandsDuringClone`: no thread starts on a tree that is still being cloned.
pub fn reject_during_clone(command: &Value) -> Option<Value> {
    let project_id = match command["type"].as_str() {
        Some("thread.create") => command["projectId"].as_str(),
        Some("thread.turn.start") => command["bootstrap"]["createThread"]["projectId"].as_str(),
        _ => None,
    }?;
    let clone = get(project_id)?;
    let message = match clone["phase"].as_str() {
        Some("done") => return None,
        Some("running") => "The repository is still being cloned.",
        _ => "The repository was not cloned. Retry the clone first.",
    };
    Some(json!({"_tag": "OrchestrationDispatchCommandError", "message": message}))
}

/// `subscribeProjectClones`: the current list, then each list published.
pub fn subscribe() -> mpsc::Receiver<Vec<Value>> {
    let mut updates = tracker().1.subscribe();
    let (tx, rx) = mpsc::channel(16);
    let _ = tx.try_send(vec![lock().list()]);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = tx.closed() => break,
                update = updates.recv() => match update {
                    Ok(list) => {
                        if tx.send(vec![list]).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let latest = lock().list();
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
