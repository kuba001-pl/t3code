//! The workflow engine's process: T3's own `workflows/` source, bundled as `workflow-worker.mjs`
//! (`rust/node-worker/workflow-worker.ts`) and run on the bundled Node (`node_runtime`). It works
//! on this server's `statev2.sqlite` and asks for everything else over stdio (`workflow_host`).
//!
//! It runs only while workflows are on and there is something to run: a definition file, a run
//! kept in the database, or a definition being saved. Until then `workflows.rs` answers alone.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch};

use crate::SharedState;
use crate::provider::child::{GroupChild, next_line};

/// How long the engine may take to put its runs down when it is stopped.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How soon an engine that did not start is tried again (`HELD_RETRY`).
pub const RETRY: Duration = Duration::from_secs(15);
/// Loading definitions is bounded by the engine itself (20 s per file).
const READY_TIMEOUT: Duration = Duration::from_secs(60);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn stopped() -> Exit {
    Exit::Failure {
        cause: vec![CauseReason::Die {
            defect: json!({"name": "Error", "message": "The workflow engine stopped."}),
        }],
    }
}

fn parse_exit(exit: &Value) -> Exit {
    if exit["_tag"] == "Success" {
        return Exit::Success {
            value: exit["value"].clone(),
        };
    }
    serde_json::from_value(exit.clone()).unwrap_or_else(|_| stopped())
}

#[derive(Default)]
struct Calls {
    pending: HashMap<u64, oneshot::Sender<Exit>>,
    streams: HashMap<u64, mpsc::Sender<Vec<Value>>>,
    hosted: HashMap<u64, tokio::task::AbortHandle>,
    ended: bool,
}

pub struct Worker {
    frames: mpsc::UnboundedSender<Value>,
    calls: Mutex<Calls>,
    next_id: AtomicU64,
    ended: watch::Sender<bool>,
    child: tokio::sync::Mutex<Option<GroupChild>>,
}

impl Worker {
    async fn spawn(state: &SharedState) -> Result<Arc<Self>, String> {
        let runtime = tokio::task::spawn_blocking(crate::node_runtime::runtime)
            .await
            .map_err(|error| error.to_string())??;
        let entry = runtime.worker("workflow-worker");
        if !entry.is_file() {
            return Err(format!("{} is missing.", entry.display()));
        }
        let mut command = Command::new(&runtime.node);
        command
            .arg(entry)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn(&mut command)
            .map_err(|error| format!("{}: {error}", runtime.node.display()))?;
        let (stdin, stdout, stderr) = {
            let child = child.inner();
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        };
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (stdin, stdout, stderr) else {
            return Err("its pipes are missing".into());
        };
        let (frames, mut outgoing) = mpsc::unbounded_channel::<Value>();
        let worker = Arc::new(Self {
            frames,
            calls: Mutex::default(),
            next_id: AtomicU64::new(0),
            ended: watch::channel(false).0,
            child: tokio::sync::Mutex::new(Some(child)),
        });
        tokio::spawn(async move {
            while let Some(frame) = outgoing.recv().await {
                let mut line = frame.to_string();
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        // Its log, and what definitions print, belong in this server's log.
        tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            while let Ok(read) = stderr.read(&mut chunk).await {
                if read == 0 {
                    return;
                }
                eprint!("{}", String::from_utf8_lossy(&chunk[..read]));
            }
        });
        worker.send(json!({
            "type": "init",
            "dbPath": state.config.db_path(),
            "workflowsDir": state.config.base_dir.join("workflows"),
            "environmentId": state.environment_id,
            "linksDisabled": crate::host::managed_policy::links_disabled(),
            "settings": state.host.settings.get(),
        }));
        let (ready, is_ready) = oneshot::channel();
        let (reader, state) = (worker.clone(), state.clone());
        tokio::spawn(async move {
            let mut ready = Some(ready);
            let mut lines = BufReader::new(stdout);
            let mut buffer = Vec::new();
            while let Some(line) = next_line(&mut lines, &mut buffer).await {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if frame["type"] == "ready" {
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                } else {
                    reader.receive(&state, frame).await;
                }
            }
            reader.finish();
        });
        match tokio::time::timeout(READY_TIMEOUT, is_ready).await {
            Ok(Ok(())) => Ok(worker),
            outcome => {
                worker.close().await;
                Err(match outcome {
                    Err(_) => "it did not start in time".into(),
                    _ => "it exited while starting; the server log says why".into(),
                })
            }
        }
    }

    pub fn send(&self, frame: Value) {
        let _ = self.frames.send(frame);
    }

    async fn receive(self: &Arc<Self>, state: &SharedState, frame: Value) {
        let Some(id) = frame["id"].as_u64() else {
            return;
        };
        match frame["type"].as_str() {
            Some("exit") => {
                let mut calls = lock(&self.calls);
                calls.streams.remove(&id);
                if let Some(reply) = calls.pending.remove(&id) {
                    let _ = reply.send(parse_exit(&frame["exit"]));
                }
            }
            Some("chunk") => {
                let stream = lock(&self.calls).streams.get(&id).cloned();
                if let (Some(stream), Some(values)) = (stream, frame["values"].as_array()) {
                    // A slow watcher must not hold up the engine's other answers.
                    if stream.try_send(values.clone()).is_err() {
                        lock(&self.calls).streams.remove(&id);
                        self.send(json!({"type": "cancel", "id": id}));
                    }
                }
            }
            Some("host") => {
                let (worker, state) = (self.clone(), state.clone());
                let mut calls = lock(&self.calls);
                let task = tokio::spawn(async move {
                    let method = frame["method"].as_str().unwrap_or_default();
                    let result = crate::workflow_host::answer(&state, method, &frame["args"]).await;
                    // Registered before this can run: the lock is held until it is.
                    lock(&worker.calls).hosted.remove(&id);
                    worker.send(match result {
                        Ok(value) => {
                            json!({"type": "hostResult", "id": id, "ok": true, "value": value})
                        }
                        Err(error) => {
                            json!({"type": "hostResult", "id": id, "ok": false, "error": error})
                        }
                    });
                });
                calls.hosted.insert(id, task.abort_handle());
            }
            Some("hostCancel") => {
                if let Some(task) = lock(&self.calls).hosted.remove(&id) {
                    task.abort();
                }
            }
            _ => {}
        }
    }

    /// The process is gone: nothing it was asked will be answered.
    fn finish(&self) {
        let mut calls = lock(&self.calls);
        calls.ended = true;
        for (_, reply) in calls.pending.drain() {
            let _ = reply.send(stopped());
        }
        calls.streams.clear();
        for (_, task) in calls.hosted.drain() {
            task.abort();
        }
        drop(calls);
        self.ended.send_replace(true);
    }

    pub fn is_alive(&self) -> bool {
        !*self.ended.borrow()
    }

    /// Asks the engine for `tag` and waits for its exit. `more` adds fields to the frame.
    pub async fn call(&self, tag: &str, payload: &Value, more: Value) -> Exit {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (reply, answer) = oneshot::channel();
        {
            let mut calls = lock(&self.calls);
            if calls.ended {
                return stopped();
            }
            calls.pending.insert(id, reply);
        }
        let mut frame = json!({"type": "call", "id": id, "tag": tag, "payload": payload});
        if let (Some(frame), Value::Object(more)) = (frame.as_object_mut(), more) {
            frame.extend(more);
        }
        self.send(frame);
        answer.await.unwrap_or_else(|_| stopped())
    }

    /// Opens a stream; dropping the subscription ends it in the engine.
    pub fn subscribe(self: &Arc<Self>, tag: &str, payload: &Value) -> Subscription {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, chunks) = mpsc::channel(256);
        {
            let mut calls = lock(&self.calls);
            if !calls.ended {
                calls.streams.insert(id, tx);
            }
        }
        self.send(json!({"type": "subscribe", "id": id, "tag": tag, "payload": payload}));
        Subscription {
            worker: self.clone(),
            id,
            chunks,
        }
    }

    async fn close(&self) {
        let Some(mut child) = self.child.lock().await.take() else {
            return;
        };
        self.send(json!({"type": "close"}));
        child.stop(false, CLOSE_TIMEOUT).await;
        self.finish();
    }
}

pub struct Subscription {
    worker: Arc<Worker>,
    id: u64,
    pub chunks: mpsc::Receiver<Vec<Value>>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if lock(&self.worker.calls).streams.remove(&self.id).is_some() {
            self.worker.send(json!({"type": "cancel", "id": self.id}));
        }
    }
}

/// Where the engine stands. `Idle` is workflows off, or on with nothing to run.
#[derive(Clone, Default)]
pub enum Phase {
    #[default]
    Idle,
    Running(Arc<Worker>),
    /// It should run and could not start: why, and when that was.
    Failed(String, Instant),
}

pub struct Engine {
    phase: watch::Sender<Phase>,
    /// One start or stop at a time; callers during one wait for what comes out of it.
    turn: tokio::sync::Mutex<()>,
    stopping: AtomicBool,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            phase: watch::channel(Phase::Idle).0,
            turn: tokio::sync::Mutex::default(),
            stopping: AtomicBool::new(false),
        }
    }
}

impl Engine {
    pub fn watch(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    /// Brings the engine in line with `wanted` and says where it stands.
    pub async fn settle(&self, state: &SharedState, wanted: bool) -> Phase {
        let _turn = self.turn.lock().await;
        let current = self.phase.borrow().clone();
        if self.stopping.load(Ordering::SeqCst) {
            return Phase::Idle;
        }
        let next = match (&current, wanted) {
            (Phase::Running(worker), true) if worker.is_alive() => return current,
            (Phase::Running(worker), false) => {
                worker.close().await;
                Phase::Idle
            }
            (Phase::Idle, false) => return current,
            // Every watcher asks again when the phase changes, so trying each time would have
            // them set each other off.
            (Phase::Failed(_, at), true) if at.elapsed() < RETRY => return current,
            (_, false) => Phase::Idle,
            (_, true) => match Worker::spawn(state).await {
                Ok(worker) => Phase::Running(worker),
                Err(problem) => {
                    let problem = format!("The workflow engine did not start: {problem}");
                    eprintln!("{problem}");
                    Phase::Failed(problem, Instant::now())
                }
            },
        };
        self.phase.send_replace(next.clone());
        next
    }

    /// Resolves when a running engine ends without being asked to.
    pub async fn ended(&self) {
        let phase = self.phase.borrow().clone();
        match phase {
            Phase::Running(worker) => {
                let mut ended = worker.ended.subscribe();
                let _ = ended.wait_for(|ended| *ended).await;
            }
            _ => std::future::pending().await,
        }
    }

    /// Hands a running engine the settings as they are now.
    pub fn settings_changed(&self, state: &SharedState) {
        if let Phase::Running(worker) = &*self.phase.borrow() {
            worker.send(json!({"type": "settings", "settings": state.host.settings.get()}));
        }
    }

    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _turn = self.turn.lock().await;
        let phase = self.phase.borrow().clone();
        if let Phase::Running(worker) = phase {
            worker.close().await;
        }
    }
}
