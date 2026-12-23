//! A DevTools-protocol connection: one pipe or socket, many sessions. Everything the browser
//! sends is handled in order on one task, so a command's answer is never seen before the events
//! that came ahead of it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

use super::error::{Error, Kind, Result};

pub(super) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Listener = Arc<dyn Fn(&str, &Value) + Send + Sync>;

type Then = Box<dyn FnOnce(Result<Value>) + Send>;

enum Answer {
    Later(oneshot::Sender<Result<Value>>),
    /// Runs in the order of the browser's messages, ahead of any event that follows.
    Now(Then),
}

impl Answer {
    fn give(self, result: Result<Value>) {
        match self {
            Self::Later(channel) => {
                let _ = channel.send(result);
            }
            Self::Now(then) => then(result),
        }
    }
}

struct Pending {
    method: String,
    answer: Answer,
}

struct SessionState {
    id: Option<String>,
    parent: Option<Weak<SessionState>>,
    pending: Mutex<HashMap<u64, Pending>>,
    /// Each with the session it reports on, when that is not this one.
    listeners: Mutex<Vec<(Option<Weak<SessionState>>, Listener)>>,
    closed: AtomicBool,
    crashed: AtomicBool,
}

struct Shared {
    next_id: AtomicU64,
    out: mpsc::UnboundedSender<String>,
    sessions: Mutex<HashMap<String, Arc<SessionState>>>,
    root: Arc<SessionState>,
    closed: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct Connection {
    shared: Arc<Shared>,
}

#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
    state: Arc<SessionState>,
}

impl SessionState {
    fn new(id: Option<String>, parent: Option<Weak<Self>>) -> Arc<Self> {
        Arc::new(Self {
            id,
            parent,
            pending: Mutex::default(),
            listeners: Mutex::default(),
            closed: AtomicBool::new(false),
            crashed: AtomicBool::new(false),
        })
    }

    fn gone(&self) -> Error {
        if self.crashed.load(Ordering::Acquire) {
            Error::crashed()
        } else {
            Error::closed()
        }
    }

    fn reject_all(&self) {
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, waiting) in pending {
            waiting.answer.give(Err(self.gone()));
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.reject_all();
        lock(&self.listeners).clear();
    }
}

impl Shared {
    fn receive(&self, text: &str) {
        let Ok(mut message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let session = match message["sessionId"].as_str() {
            None => Some(self.root.clone()),
            Some(id) => lock(&self.sessions).get(id).cloned(),
        };
        let Some(session) = session else { return };
        if let Some(id) = message["id"].as_u64() {
            let Some(waiting) = lock(&session.pending).remove(&id) else {
                return;
            };
            let answer = match message.get("error") {
                Some(error) => Err(Error::new(
                    Kind::Protocol,
                    format!(
                        "Protocol error ({}): {}",
                        waiting.method,
                        error["message"].as_str().unwrap_or_default()
                    ),
                )),
                None => Ok(message["result"].take()),
            };
            waiting.answer.give(answer);
        } else if let Some(method) = message["method"].as_str() {
            let listeners = lock(&session.listeners).clone();
            for (_, listener) in listeners {
                listener(method, &message["params"]);
            }
        }
    }

    fn end(&self) {
        if self.closed.send_replace(true) {
            return;
        }
        let sessions = std::mem::take(&mut *lock(&self.sessions));
        for session in sessions.values() {
            session.close();
        }
        self.root.close();
    }
}

impl Connection {
    fn new() -> (Self, mpsc::UnboundedReceiver<String>) {
        let (out, queued) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            next_id: AtomicU64::new(1),
            out,
            sessions: Mutex::default(),
            root: SessionState::new(None, None),
            closed: watch::Sender::new(false),
        });
        (Self { shared }, queued)
    }

    /// Messages separated by a zero byte, as `--remote-debugging-pipe` speaks.
    pub fn over_pipe(
        reader: impl AsyncRead + Unpin + Send + 'static,
        mut writer: impl AsyncWrite + Unpin + Send + 'static,
    ) -> Self {
        let (connection, mut queued) = Self::new();
        let mut closed = connection.shared.closed.subscribe();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    message = queued.recv() => message,
                    _ = closed.wait_for(|closed| *closed) => None,
                };
                let Some(message) = message else { return };
                let mut bytes = message.into_bytes();
                bytes.push(0);
                if writer.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        });
        let shared = connection.shared.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::with_capacity(1 << 16, reader);
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                match reader.read_until(0, &mut buffer).await {
                    Ok(read) if read > 0 && buffer.last() == Some(&0) => {
                        shared.receive(&String::from_utf8_lossy(&buffer[..read - 1]));
                    }
                    _ => break,
                }
            }
            shared.end();
        });
        connection
    }

    /// A browser's `webSocketDebuggerUrl`.
    pub async fn over_socket(url: &str) -> Result<Self> {
        let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        config.max_message_size = Some(256 << 20);
        config.max_frame_size = Some(256 << 20);
        let (socket, _) = tokio_tungstenite::connect_async_with_config(url, Some(config), true)
            .await
            .map_err(|error| Error::other(error.to_string()))?;
        let (connection, mut queued) = Self::new();
        let (mut sink, mut stream) = socket.split();
        let mut closed = connection.shared.closed.subscribe();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    message = queued.recv() => message,
                    _ = closed.wait_for(|closed| *closed) => None,
                };
                let Some(message) = message else { break };
                if sink.send(Message::text(message)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let shared = connection.shared.clone();
        let mut ended = connection.shared.closed.subscribe();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    message = stream.next() => message,
                    _ = ended.wait_for(|closed| *closed) => None,
                };
                match message {
                    Some(Ok(Message::Text(text))) => shared.receive(&text),
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            shared.end();
        });
        Ok(connection)
    }

    pub fn root(&self) -> Session {
        Session {
            shared: self.shared.clone(),
            state: self.shared.root.clone(),
        }
    }

    pub fn is_closed(&self) -> bool {
        *self.shared.closed.borrow()
    }

    /// Ends the connection from this side.
    pub fn close(&self) {
        self.shared.end();
    }

    pub async fn closed(&self) {
        let _ = self
            .shared
            .closed
            .subscribe()
            .wait_for(|closed| *closed)
            .await;
    }

    /// A second session with the browser, so what T3 attaches does not mix with the pages' own.
    pub async fn browser_session(&self) -> Result<Session> {
        let root = self.root();
        let answer = root.send("Target.attachToBrowserTarget", json!({})).await?;
        Ok(root.child(answer["sessionId"].as_str().unwrap_or_default()))
    }
}

impl Session {
    /// The session `id`, which the browser opened under this one.
    pub fn child(&self, id: &str) -> Self {
        let state = SessionState::new(Some(id.to_owned()), Some(Arc::downgrade(&self.state)));
        if *self.shared.closed.borrow() {
            state.close();
        } else {
            lock(&self.shared.sessions).insert(id.to_owned(), state.clone());
        }
        Self {
            shared: self.shared.clone(),
            state,
        }
    }

    pub fn id(&self) -> Option<&str> {
        self.state.id.as_deref()
    }

    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    pub fn is_closed(&self) -> bool {
        self.state.closed.load(Ordering::Acquire)
    }

    /// Runs `listener` for every event of this session, on the connection's own task.
    pub fn listen(&self, listener: impl Fn(&str, &Value) + Send + Sync + 'static) {
        lock(&self.state.listeners).push((None, Arc::new(listener)));
    }

    fn dispatch(&self, method: &str, params: Value, answer: Answer) {
        let gone = self.state.closed.load(Ordering::Acquire)
            || self.state.crashed.load(Ordering::Acquire)
            || *self.shared.closed.borrow();
        if gone {
            answer.give(Err(self.state.gone()));
            return;
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        lock(&self.state.pending).insert(
            id,
            Pending {
                method: method.to_owned(),
                answer,
            },
        );
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = &self.state.id {
            message["sessionId"] = json!(session);
        }
        let _ = self.shared.out.send(message.to_string());
        // The connection may have ended between the check and the insert.
        if *self.shared.closed.borrow() {
            self.state.reject_all();
        }
    }

    /// Sends now; the answer can be awaited later or dropped.
    pub fn post(&self, method: &str, params: Value) -> impl Future<Output = Result<Value>> + use<> {
        let (answer, received) = oneshot::channel();
        self.dispatch(method, params, Answer::Later(answer));
        async move { received.await.unwrap_or_else(|_| Err(Error::closed())) }
    }

    /// Sends now and handles the answer on the connection's task, before any later event.
    pub fn then(
        &self,
        method: &str,
        params: Value,
        then: impl FnOnce(Result<Value>) + Send + 'static,
    ) {
        self.dispatch(method, params, Answer::Now(Box::new(then)));
    }

    pub async fn send(&self, method: &str, params: Value) -> Result<Value> {
        self.post(method, params).await
    }

    /// Fails everything that waits for the renderer, which will never answer.
    pub fn mark_crashed(&self) {
        self.state.crashed.store(true, Ordering::Release);
        self.state.reject_all();
    }

    /// The browser ended the session `id` it had opened under this one.
    pub fn end_child(&self, id: &str) {
        let ended = lock(&self.shared.sessions).remove(id);
        if let Some(ended) = ended {
            ended.close();
        }
    }

    pub fn dispose(&self) {
        if let Some(id) = &self.state.id {
            lock(&self.shared.sessions).remove(id);
        }
        self.state.close();
    }

    pub async fn detach(&self) {
        if self.is_closed() {
            return;
        }
        let resumed = self.post("Runtime.runIfWaitingForDebugger", json!({}));
        let _ = resumed.await;
        if let Some(parent) = self.state.parent.as_ref().and_then(Weak::upgrade) {
            let parent = Self {
                shared: self.shared.clone(),
                state: parent,
            };
            let _ = parent
                .send("Target.detachFromTarget", json!({"sessionId": self.id()}))
                .await;
        }
        self.dispose();
    }

    /// Follows the end of this session when the browser reports it on the parent.
    pub fn on_close(&self, ended: impl Fn() + Send + Sync + 'static) {
        let Some(parent) = self.state.parent.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let id = self.state.id.clone();
        let state = Arc::downgrade(&self.state);
        let shared = Arc::downgrade(&self.shared);
        let mut listeners = lock(&parent.listeners);
        listeners.retain(|(about, _)| {
            about.as_ref().is_none_or(|about| {
                about
                    .upgrade()
                    .is_some_and(|about| !about.closed.load(Ordering::Acquire))
            })
        });
        let about = Some(state.clone());
        let listener: Listener = Arc::new(move |method, params| {
            if method != "Target.detachedFromTarget"
                || params["sessionId"].as_str() != id.as_deref()
            {
                return;
            }
            if let (Some(state), Some(shared)) = (state.upgrade(), shared.upgrade()) {
                if let Some(id) = &id {
                    lock(&shared.sessions).remove(id);
                }
                state.close();
            }
            ended();
        });
        listeners.push((about, listener));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn answers_follow_the_events_before_them_and_a_closed_pipe_fails_what_waits() {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (read, write) = tokio::io::split(ours);
        let connection = Connection::over_pipe(read, write);
        let (theirs_read, mut theirs_write) = tokio::io::split(theirs);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        connection
            .root()
            .listen(move |method, _| lock(&log).push(method.to_owned()));
        let answer = connection.root().post("Browser.getVersion", json!({}));
        let mut lines = BufReader::new(theirs_read);
        let mut sent = Vec::new();
        lines.read_until(0, &mut sent).await.unwrap();
        let sent: Value = serde_json::from_slice(&sent[..sent.len() - 1]).unwrap();
        let reply = format!(
            "{{\"method\":\"A\",\"params\":{{}}}}\0{{\"id\":{},\"result\":{{\"ok\":true}}}}\0",
            sent["id"]
        );
        theirs_write.write_all(reply.as_bytes()).await.unwrap();
        assert_eq!(answer.await.unwrap(), json!({"ok": true}));
        assert_eq!(*lock(&seen), vec!["A"]);
        let waiting = connection.root().post("Page.enable", json!({}));
        drop((lines, theirs_write));
        assert_eq!(waiting.await.unwrap_err().kind, Kind::Closed);
    }
}
