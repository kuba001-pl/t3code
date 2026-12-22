//! One terminal's link to the server (`terminalSession.ts` and the drawer's write path).
//!
//! Everything heavy runs on the network runtime: attach events are parsed into the emulator there,
//! emulator replies are written back from there, and the UI only hears "repaint" (coalesced to one
//! wake per frame) or a status change. Writes go out in order, one call at a time; keys typed while
//! a write is in flight are sent together in the next one. Resizes wait for the grid to settle.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use t3_client::{Client, StreamEvent};
use tokio::sync::{mpsc, watch};

use super::emulator::{Emulator, GridSize};
use crate::bridge::{self, Pump};

/// `DEFAULT_MAX_TERMINAL_BUFFER_BYTES`: history the server replays on attach.
const MAX_HISTORY_BYTES: u64 = 512 * 1024;
/// The surface reports a new grid this long after it stops changing.
const RESIZE_SETTLE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalKey {
    pub thread_id: String,
    pub terminal_id: String,
}

/// What the UI hears from the network side.
#[derive(Debug)]
pub enum Wake {
    /// New output (or a reset) is in the emulator.
    Repaint,
    Status(String),
    /// The shell exited or the session closed: the tab goes away.
    Ended,
}

/// The attach, writer and resize tasks; dropping it detaches.
pub struct Connection {
    pub handle: Handle,
    _pumps: [Pump; 3],
}

/// What the view uses to read the grid and send input; cheap to clone into paint closures.
#[derive(Clone)]
pub struct Handle {
    pub emulator: Arc<Mutex<Emulator>>,
    dirty: Arc<AtomicBool>,
    writes: mpsc::UnboundedSender<Write>,
    resize: Arc<watch::Sender<Option<GridSize>>>,
}

enum Write {
    Input(String),
    Reply(String),
}

pub fn lock(emulator: &Mutex<Emulator>) -> MutexGuard<'_, Emulator> {
    emulator.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The server's attach payload.
pub struct AttachTarget {
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub env: Value,
    pub size: GridSize,
}

impl Connection {
    /// Attaches to (opening if needed) the terminal; `wake` receives UI notifications.
    pub fn attach(
        client: Client,
        key: TerminalKey,
        target: AttachTarget,
        wake: mpsc::UnboundedSender<Wake>,
    ) -> Self {
        let emulator = Arc::new(Mutex::new(Emulator::new(target.size)));
        let dirty = Arc::new(AtomicBool::new(false));
        let (writes, write_rx) = mpsc::unbounded_channel();
        let (resize, resize_rx) = watch::channel(None);

        let reader = bridge::spawn_task(read_events(
            client.clone(),
            key.clone(),
            target,
            emulator.clone(),
            dirty.clone(),
            writes.clone(),
            wake,
        ));
        let writer = bridge::spawn_task(write_loop(client.clone(), key.clone(), write_rx));
        let resizer = bridge::spawn_task(resize_loop(client, key, resize_rx));
        Self {
            handle: Handle {
                emulator,
                dirty,
                writes,
                resize: Arc::new(resize),
            },
            _pumps: [reader, writer, resizer],
        }
    }
}

impl Handle {
    /// Call right before repainting, so output that lands after it wakes the UI again.
    pub fn clear_dirty(&self) {
        self.dirty.store(false, Ordering::Release);
    }

    pub fn write(&self, data: String) {
        if !data.is_empty() {
            let _ = self.writes.send(Write::Input(data));
        }
    }

    /// Resizes the emulator now and tells the PTY once the size settles.
    pub fn resize(&self, size: GridSize) {
        let changed = {
            let mut emulator = lock(&self.emulator);
            let changed = emulator.size() != size;
            emulator.resize(size);
            changed
        };
        if changed {
            self.resize.send_replace(Some(size));
        }
    }
}

fn payload(key: &TerminalKey) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert("threadId".into(), json!(key.thread_id));
    map.insert("terminalId".into(), json!(key.terminal_id));
    map
}

async fn read_events(
    client: Client,
    key: TerminalKey,
    target: AttachTarget,
    emulator: Arc<Mutex<Emulator>>,
    dirty: Arc<AtomicBool>,
    writes: mpsc::UnboundedSender<Write>,
    wake: mpsc::UnboundedSender<Wake>,
) {
    let mut input = payload(&key);
    input.insert("cwd".into(), json!(target.cwd));
    if let Some(path) = &target.worktree_path {
        input.insert("worktreePath".into(), json!(path));
    }
    input.insert("env".into(), target.env);
    input.insert("cols".into(), json!(target.size.cols));
    input.insert("rows".into(), json!(target.size.rows));
    input.insert("maxHistoryBytes".into(), json!(MAX_HISTORY_BYTES));
    input.insert("supportsSnapshotSequenceState".into(), json!(true));
    let mut subscription = match client.stream::<Value>("terminal.attach", Value::Object(input)) {
        Ok(subscription) => subscription,
        Err(error) => {
            write_system_line(&emulator, &error.to_string());
            let _ = wake.send(Wake::Repaint);
            return;
        }
    };
    let mut generation: Option<String> = None;
    while let Some(event) = subscription.next().await {
        let event = match event {
            Ok(StreamEvent::Item(event)) => event,
            // A fresh snapshot follows a resubscribe.
            Ok(StreamEvent::Resubscribed) => continue,
            Err(error) => {
                write_system_line(&emulator, &error.to_string());
                let _ = wake.send(Wake::Repaint);
                return;
            }
        };
        let mut ended = false;
        let mut status = None;
        let replies = {
            let mut emulator = lock(&emulator);
            match event["type"].as_str().unwrap_or_default() {
                "snapshot" | "restarted" => {
                    let snapshot = &event["snapshot"];
                    let history = snapshot["history"].as_str().unwrap_or_default();
                    let next_generation = snapshot["sessionGeneration"].as_str().map(str::to_owned);
                    let incremental = snapshot["incremental"].as_bool() == Some(true)
                        && next_generation == generation
                        && event["type"] == "snapshot";
                    if incremental {
                        emulator.advance(history);
                    } else {
                        emulator.reset_and_write(history);
                    }
                    generation = next_generation;
                    status = snapshot["status"].as_str().map(str::to_owned);
                    if let Some(error) = snapshot["error"].as_str() {
                        emulator.advance(&format!("\r\n[terminal] {error}\r\n"));
                    }
                }
                "output" => {
                    emulator.advance(event["data"].as_str().unwrap_or_default());
                }
                "cleared" => {
                    let pending = event["pendingControlSequence"].as_str().unwrap_or_default();
                    emulator.reset_and_write(pending);
                }
                "exited" => {
                    emulator.advance("\r\n[terminal] Process exited\r\n");
                    status = Some("exited".into());
                    ended = true;
                }
                "closed" => {
                    emulator.advance("\r\n[terminal] Terminal closed\r\n");
                    status = Some("closed".into());
                    ended = true;
                }
                "error" => {
                    let message = event["message"].as_str().unwrap_or("Terminal error");
                    emulator.advance(&format!("\r\n[terminal] {message}\r\n"));
                }
                _ => {}
            }
            emulator.take_replies()
        };
        for reply in replies {
            let _ = writes.send(Write::Reply(reply));
        }
        if let Some(status) = status {
            let _ = wake.send(Wake::Status(status));
        }
        // The UI clears the flag before it repaints, so later output wakes it again.
        if !dirty.swap(true, Ordering::AcqRel) {
            let _ = wake.send(Wake::Repaint);
        }
        if ended {
            let _ = wake.send(Wake::Ended);
        }
    }
}

fn write_system_line(emulator: &Mutex<Emulator>, message: &str) {
    lock(emulator).advance(&format!("\r\n[terminal] {message}\r\n"));
}

async fn write_loop(client: Client, key: TerminalKey, mut rx: mpsc::UnboundedReceiver<Write>) {
    while let Some(first) = rx.recv().await {
        let (mut data, reply) = match first {
            Write::Input(data) => (data, false),
            Write::Reply(data) => (data, true),
        };
        // Coalesce whatever queued up behind the previous call, keeping replies separate.
        let mut held = None;
        while let Ok(next) = rx.try_recv() {
            match (next, reply) {
                (Write::Input(more), false) | (Write::Reply(more), true) => data.push_str(&more),
                (other, _) => {
                    held = Some(other);
                    break;
                }
            }
        }
        send_write(&client, &key, data, reply).await;
        if let Some(held) = held {
            let (data, reply) = match held {
                Write::Input(data) => (data, false),
                Write::Reply(data) => (data, true),
            };
            send_write(&client, &key, data, reply).await;
        }
    }
}

async fn send_write(client: &Client, key: &TerminalKey, data: String, reply: bool) {
    let mut input = payload(key);
    input.insert("data".into(), json!(data));
    if reply {
        input.insert("reply".into(), json!(true));
    }
    let _ = client
        .call::<Value>("terminal.write", Value::Object(input))
        .await;
}

async fn resize_loop(client: Client, key: TerminalKey, mut rx: watch::Receiver<Option<GridSize>>) {
    let mut sent: Option<GridSize> = None;
    while rx.changed().await.is_ok() {
        // Wait until the size stops changing.
        loop {
            tokio::select! {
                changed = rx.changed() => if changed.is_err() { return },
                () = tokio::time::sleep(RESIZE_SETTLE) => break,
            }
        }
        let Some(size) = *rx.borrow_and_update() else {
            continue;
        };
        if sent == Some(size) {
            continue;
        }
        let mut input = payload(&key);
        input.insert("cols".into(), json!(size.cols.clamp(1, 1000)));
        input.insert("rows".into(), json!(size.rows.clamp(1, 500)));
        let input = Value::Object(input);
        // One retry, as the web does.
        let first = client.call::<Value>("terminal.resize", input.clone()).await;
        if first.is_err()
            && client
                .call::<Value>("terminal.resize", input)
                .await
                .is_err()
        {
            continue;
        }
        sent = Some(size);
    }
}

/// `terminal.close` with `deleteHistory`; falls back to typing `exit` (as the web does).
pub async fn close(client: Client, key: TerminalKey) {
    let mut input = payload(&key);
    input.insert("deleteHistory".into(), json!(true));
    if client
        .call::<Value>("terminal.close", Value::Object(input))
        .await
        .is_err()
    {
        send_write(&client, &key, "exit\n".into(), false).await;
    }
}
