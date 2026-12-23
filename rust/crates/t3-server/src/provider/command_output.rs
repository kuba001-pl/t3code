//! `CommandOutputHub`: live command output bypasses orchestration events. Adapters append raw
//! chunks; `orchestration.subscribeCommandOutput` sends an expanded row the folded tail, then
//! coalesced appends, then the persisted output once the row settles.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

use crate::orchestration::engine::{Engine, Published};
use t3_protocol::rpc::{CauseReason, Exit};
use t3_protocol::terminal_output::{
    TERMINAL_OUTPUT_TAIL_CHARS, TerminalOutputScreenState, command_item_output,
    format_terminal_output, normalize_terminal_output, terminal_output_resume_text,
};

/// Fastest a subscriber receives frames while output flows.
const FRAME_INTERVAL: Duration = Duration::from_millis(100);
/// After a subscriber falls behind and is sent the whole tail, it waits this long.
const REPLACE_INTERVAL: Duration = Duration::from_millis(500);
/// Raw text (UTF-16 units) a subscriber may accumulate before it is sent the tail instead.
const MAX_APPEND_CHARS: usize = 16 * 1024;
const MAX_LIVE_COMMANDS: usize = 64;
/// Finished tails kept for settlements that omit output.
const MAX_FINISHED_COMMANDS: usize = 16;
const MAX_FINAL_SOURCE_CHARS: usize = TERMINAL_OUTPUT_TAIL_CHARS * 4;

type Key = (String, String);

#[derive(Default)]
struct SubscriberState {
    pending_append: String,
    pending_units: usize,
    needs_replace: bool,
    /// `needs_replace` was caused by the subscriber falling behind.
    overflowed: bool,
}

struct Subscriber {
    state: Mutex<SubscriberState>,
    wake: Notify,
}

/// Insertion-ordered map whose oldest entry is evicted past its limit (`setBounded`).
struct Bounded<V> {
    order: VecDeque<Key>,
    values: HashMap<Key, V>,
}

impl<V> Default for Bounded<V> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            values: HashMap::new(),
        }
    }
}

impl<V> Bounded<V> {
    fn remove(&mut self, key: &Key) -> Option<V> {
        let value = self.values.remove(key)?;
        self.order.retain(|k| k != key);
        Some(value)
    }

    fn set(&mut self, key: Key, value: V, max: usize) -> Option<Key> {
        if self.values.insert(key.clone(), value).is_some() {
            self.order.retain(|k| *k != key);
        }
        self.order.push_back(key);
        if self.values.len() <= max {
            return None;
        }
        let oldest = self.order.pop_front()?;
        self.values.remove(&oldest);
        Some(oldest)
    }
}

#[derive(Default)]
struct Inner {
    tails: Bounded<TerminalOutputScreenState>,
    finished: Bounded<TerminalOutputScreenState>,
    subscribers: HashMap<Key, Vec<Arc<Subscriber>>>,
}

#[derive(Default)]
pub struct CommandOutputHub {
    inner: Mutex<Inner>,
}

/// `isOrchestrationV2WorkActive`.
fn active(item: &Value) -> bool {
    matches!(
        item["status"].as_str(),
        Some("pending" | "running" | "waiting")
    )
}

/// `persistedCommandOutput`: the stored output folded like live output, bounded to its tail.
fn persisted(output: Option<&str>) -> (String, bool) {
    let Some(output) = output else {
        return (String::new(), false);
    };
    let units: Vec<u16> = output.encode_utf16().collect();
    let mut source: &[u16] = &units;
    if units.len() > MAX_FINAL_SOURCE_CHARS {
        // Cut at a newline to avoid splitting escape sequences.
        source = &units[units.len() - MAX_FINAL_SOURCE_CHARS..];
        if let Some(newline) = source.iter().position(|&unit| unit == u16::from(b'\n'))
            && source.len() - (newline + 1) >= TERMINAL_OUTPUT_TAIL_CHARS
        {
            source = &source[newline + 1..];
        }
    }
    let cut = source.len() != units.len();
    let (text, truncated) = normalize_terminal_output(
        &String::from_utf16_lossy(source),
        TERMINAL_OUTPUT_TAIL_CHARS,
    );
    (text, truncated || cut)
}

fn frame(kind: &str, (text, truncated): (String, bool), running: bool) -> Value {
    json!({"kind": kind, "text": text, "truncated": truncated, "running": running})
}

fn error(thread_id: &str, message: &str) -> Exit {
    Exit::Failure {
        cause: vec![CauseReason::Fail {
            error: json!({
                "_tag": "OrchestrationV2CommandOutputError",
                "threadId": thread_id,
                "message": message,
            }),
        }],
    }
}

/// What a subscription learned from the persisted row.
#[derive(Default)]
struct Observed {
    snapshot_output: Option<String>,
    settled: Option<Value>,
}

impl Observed {
    /// Settlement or a new snapshot output: the subscriber needs the whole text again.
    fn observe(&mut self, item: &Value, subscriber: &Subscriber) -> bool {
        if item["type"] != "command_execution" {
            return false;
        }
        if !active(item) {
            self.settled = Some(item.clone());
        } else if let Some(output) = item["output"].as_str()
            && self.snapshot_output.as_deref() != Some(output)
        {
            self.snapshot_output = Some(output.to_owned());
        } else {
            return false;
        }
        super::lock(&subscriber.state).needs_replace = true;
        true
    }

    /// Applies one commit's events for the subscribed row.
    fn apply(&mut self, message: &Published, key: &Key, subscriber: &Subscriber) -> bool {
        let Published::Thread { thread_id, events } = message else {
            return false;
        };
        if *thread_id != key.0 {
            return false;
        }
        let mut changed = false;
        for stored in events {
            if stored.event.kind == "turn-item.updated"
                && stored.event.payload["id"].as_str() == Some(key.1.as_str())
            {
                changed |= self.observe(&stored.event.payload, subscriber);
            }
        }
        changed
    }

    /// Everything committed since the last look; `Err` once commits were missed.
    fn drain(
        &mut self,
        published: &mut broadcast::Receiver<Arc<Published>>,
        key: &Key,
        subscriber: &Subscriber,
    ) -> Result<bool, ()> {
        let mut changed = false;
        loop {
            match published.try_recv() {
                Ok(message) => changed |= self.apply(&message, key, subscriber),
                Err(broadcast::error::TryRecvError::Lagged(_)) => return Err(()),
                Err(_) => return Ok(changed),
            }
        }
    }
}

impl CommandOutputHub {
    pub fn append(&self, thread_id: &str, item_id: &str, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let key = (thread_id.to_owned(), item_id.to_owned());
        let mut inner = super::lock(&self.inner);
        let mut tail = inner.tails.remove(&key).unwrap_or_default();
        tail.push(chunk, TERMINAL_OUTPUT_TAIL_CHARS);
        if let Some(oldest) = inner.tails.set(key.clone(), tail, MAX_LIVE_COMMANDS) {
            // Eviction invalidates viewers' state; resync on their next frame.
            for subscriber in inner.subscribers.get(&oldest).into_iter().flatten() {
                let mut state = super::lock(&subscriber.state);
                state.needs_replace = true;
                state.pending_append.clear();
                state.pending_units = 0;
            }
        }
        let units = chunk.encode_utf16().count();
        for subscriber in inner.subscribers.get(&key).into_iter().flatten() {
            {
                let mut state = super::lock(&subscriber.state);
                if !state.needs_replace {
                    state.pending_append.push_str(chunk);
                    state.pending_units += units;
                    if state.pending_units > MAX_APPEND_CHARS {
                        state.needs_replace = true;
                        state.overflowed = true;
                        state.pending_append.clear();
                        state.pending_units = 0;
                    }
                }
            }
            subscriber.wake.notify_one();
        }
    }

    /// Retains the tail briefly for settlements without output.
    pub fn finish(&self, thread_id: &str, item_id: &str) {
        let key = (thread_id.to_owned(), item_id.to_owned());
        let mut inner = super::lock(&self.inner);
        if let Some(tail) = inner.tails.remove(&key) {
            inner.finished.set(key, tail, MAX_FINISHED_COMMANDS);
        }
    }

    /// Settled command rows release their live tails (`ProviderSessionManager`'s
    /// `releaseLiveOutput`).
    pub fn release_settled(self: &Arc<Self>, engine: &Engine) {
        let mut published = engine.subscribe();
        let hub = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let message = match published.recv().await {
                    Ok(message) => message,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                let Some(hub) = hub.upgrade() else { break };
                if let Published::Thread { thread_id, events } = message.as_ref() {
                    for stored in events {
                        let item = &stored.event.payload;
                        if stored.event.kind == "turn-item.updated"
                            && item["type"] == "command_execution"
                            && !active(item)
                            && let Some(id) = item["id"].as_str()
                        {
                            hub.finish(thread_id, id);
                        }
                    }
                }
            }
        });
    }

    fn tail(&self, key: &Key) -> Option<TerminalOutputScreenState> {
        let inner = super::lock(&self.inner);
        inner
            .tails
            .values
            .get(key)
            .or_else(|| inner.finished.values.get(key))
            .cloned()
    }

    fn unsubscribe(&self, key: &Key, subscriber: &Arc<Subscriber>) {
        let mut inner = super::lock(&self.inner);
        if let Some(list) = inner.subscribers.get_mut(key) {
            list.retain(|s| !Arc::ptr_eq(s, subscriber));
            if list.is_empty() {
                inner.subscribers.remove(key);
            }
        }
    }

    /// `subscribe`: frames until the row settles (`running: false` ends the stream).
    pub fn subscribe(
        self: &Arc<Self>,
        engine: Arc<Engine>,
        thread_id: String,
        item_id: String,
    ) -> (mpsc::Receiver<Vec<Value>>, oneshot::Receiver<Exit>) {
        let key = (thread_id, item_id);
        let subscriber = Arc::new(Subscriber {
            state: Mutex::new(SubscriberState {
                needs_replace: true,
                ..SubscriberState::default()
            }),
            wake: Notify::new(),
        });
        // Subscribe before reading to avoid losing intervening chunks.
        super::lock(&self.inner)
            .subscribers
            .entry(key.clone())
            .or_default()
            .push(subscriber.clone());
        let published = engine.subscribe();
        let (tx, rx) = mpsc::channel(16);
        let (exit_tx, exit_rx) = oneshot::channel();
        let hub = self.clone();
        tokio::spawn(async move {
            let result = hub.stream(&engine, published, &key, &subscriber, &tx).await;
            hub.unsubscribe(&key, &subscriber);
            if let Err(message) = result {
                let _ = exit_tx.send(error(&key.0, message));
            }
        });
        (rx, exit_rx)
    }

    async fn stream(
        &self,
        engine: &Engine,
        mut published: broadcast::Receiver<Arc<Published>>,
        key: &Key,
        subscriber: &Subscriber,
        tx: &mpsc::Sender<Vec<Value>>,
    ) -> Result<(), &'static str> {
        const LOST: &str = "Lost the thread's event stream.";
        let (thread_id, item_id) = key.clone();
        let item = engine
            .read(move |connection| {
                use rusqlite::OptionalExtension;
                connection
                    .query_row(
                        "SELECT payload_json FROM orchestration_v2_projection_turn_items
                         WHERE thread_id = ?1 AND turn_item_id = ?2",
                        [&thread_id, &item_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
            })
            .await
            .map_err(|_| "Failed to read command output.")?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        // Non-command rows would hold output subscriptions open forever.
        let item = match item {
            Some(item) if item["type"] == "command_execution" => item,
            _ => return Err("No such command."),
        };
        let mut observed = Observed::default();
        if !observed
            .drain(&mut published, key, subscriber)
            .map_err(|()| LOST)?
        {
            observed.observe(&item, subscriber);
        }
        subscriber.wake.notify_one();
        let mut last_frame: Option<tokio::time::Instant> = None;
        let mut throttle = FRAME_INTERVAL;
        loop {
            tokio::select! {
                () = subscriber.wake.notified() => {}
                message = published.recv() => match message {
                    Ok(message) => {
                        if !observed.apply(&message, key, subscriber) {
                            continue;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => return Err(LOST),
                    Err(broadcast::error::RecvError::Closed) => continue,
                },
                () = tx.closed() => return Ok(()),
            }
            if let Some(at) = last_frame
                && at.elapsed() < throttle
            {
                tokio::time::sleep(throttle - at.elapsed()).await;
            }
            observed
                .drain(&mut published, key, subscriber)
                .map_err(|()| LOST)?;
            last_frame = Some(tokio::time::Instant::now());
            throttle = FRAME_INTERVAL;
            let tail = self.tail(key);
            let next = if let Some(settled) = &observed.settled {
                match &tail {
                    Some(tail) if settled.get("output").is_none_or(Value::is_null) => frame(
                        "replace",
                        format_terminal_output(tail, TERMINAL_OUTPUT_TAIL_CHARS),
                        false,
                    ),
                    _ => frame(
                        "replace",
                        persisted(command_item_output(settled).as_deref()),
                        false,
                    ),
                }
            } else {
                let mut state = super::lock(&subscriber.state);
                if state.needs_replace || tail.is_none() {
                    if state.overflowed {
                        throttle = REPLACE_INTERVAL;
                    }
                    state.needs_replace = false;
                    state.overflowed = false;
                    state.pending_append.clear();
                    state.pending_units = 0;
                    match &tail {
                        None => frame(
                            "replace",
                            persisted(observed.snapshot_output.as_deref()),
                            true,
                        ),
                        // Terminal state too, so clients interpret later appends identically.
                        Some(tail) => frame(
                            "replace",
                            (terminal_output_resume_text(tail), tail.truncated()),
                            true,
                        ),
                    }
                } else {
                    let text = std::mem::take(&mut state.pending_append);
                    state.pending_units = 0;
                    if text.is_empty() {
                        continue;
                    }
                    let truncated = tail
                        .as_ref()
                        .is_some_and(TerminalOutputScreenState::truncated);
                    frame("append", (text, truncated), true)
                }
            };
            let running = next["running"] == json!(true);
            if tx.send(vec![next]).await.is_err() || !running {
                return Ok(());
            }
        }
    }
}
