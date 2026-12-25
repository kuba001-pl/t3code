//! `/ws/voice`: one socket is one live transcription. Audio is worked on and answered in the
//! order it arrives (`speech/stream.ts`).

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::options::{Encoding, MAX_OPTIONS_BYTES, TranscriptionOptions};
use super::service::{MAX_CHUNK_BYTES, SpeechError, SpeechStream};
use crate::SharedState;
use crate::http::authenticate_media;

/// A recording client sends all the time. Behind a proxy a client that vanished never closes
/// this side, so silence is the only sign that it is gone.
const IDLE: Duration = Duration::from_secs(15);
/// A frame that waits this many idle periods for its answer means that the engine is stuck; the
/// client gives up after the same time.
const STALLED_PERIODS: u32 = 8;
const FAILED: &str = "Live transcription failed. Please try recording again.";

pub(crate) async fn upgrade(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if let Err(refused) =
        authenticate_media(&state, &headers, &query, "orchestration:operate").await
    {
        return match refused.status() {
            StatusCode::FORBIDDEN => StatusCode::FORBIDDEN,
            _ => StatusCode::UNAUTHORIZED,
        }
        .into_response();
    }
    match upgrade {
        Ok(upgrade) => upgrade.on_upgrade(|socket| run(state, socket)),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

enum Command {
    Start {
        options: Box<TranscriptionOptions>,
        encoding: Encoding,
        partial_text: bool,
    },
    Finish,
}

fn command(text: &str) -> Option<Command> {
    let value: Value = serde_json::from_str(text).ok()?;
    match value.get("type")?.as_str()? {
        "start" => Some(Command::Start {
            options: Box::new(TranscriptionOptions::decode(value.get("options")?)?),
            encoding: match value.get("audioEncoding").map(Value::as_str) {
                None | Some(Some("float32")) => Encoding::Float32,
                Some(Some("pcm16")) => Encoding::Pcm16,
                Some(_) => return None,
            },
            partial_text: value
                .get("partialText")
                .map_or(Some(true), Value::as_bool)?,
        }),
        "finish" => Some(Command::Finish),
        _ => None,
    }
}

/// Why a socket ends.
enum End {
    Finished,
    /// What the client is told.
    Refused(&'static str),
    /// Nobody listens any more.
    Gone,
}

impl From<SpeechError> for End {
    fn from(error: SpeechError) -> Self {
        eprintln!("live transcription operation failed. {error}");
        Self::Refused(FAILED)
    }
}

struct Session {
    state: SharedState,
    writer: SplitSink<WebSocket, Message>,
    stream: Option<SpeechStream>,
}

impl Session {
    async fn send(&mut self, event: &Value) -> Result<(), End> {
        let frame = Message::Text(event.to_string().into());
        self.writer.send(frame).await.map_err(|_| End::Gone)
    }

    async fn receive(&mut self, frame: Message) -> Result<(), End> {
        match frame {
            Message::Text(text) => {
                if text.len() > MAX_OPTIONS_BYTES {
                    return Err(End::Refused("Invalid speech stream command."));
                }
                let command = command(&text).ok_or_else(|| {
                    eprintln!("live transcription got an unknown command");
                    End::Refused(FAILED)
                })?;
                self.obey(command).await
            }
            Message::Binary(audio) => {
                if audio.len() > MAX_CHUNK_BYTES {
                    return Err(End::Refused("Speech audio chunk is too large."));
                }
                let stream = self.stream.as_mut().ok_or(End::Refused(
                    "Start speech transcription before sending audio.",
                ))?;
                let update = stream.feed(&audio).await?;
                let text = update.text.map(
                    |text| json!({ "committed": text.committed, "tentative": text.tentative }),
                );
                self.send(&json!({
                    "type": "update",
                    "revision": update.revision,
                    "text": text,
                }))
                .await
            }
            _ => Ok(()),
        }
    }

    async fn obey(&mut self, command: Command) -> Result<(), End> {
        match command {
            Command::Start {
                options,
                encoding,
                partial_text,
            } => {
                if self.stream.is_some() {
                    return Err(End::Refused("Speech stream already started."));
                }
                let speech = &self.state.speech.service;
                let settings = &self.state.host.settings;
                let stream = speech
                    .start_stream(settings, *options, encoding, partial_text)
                    .await?;
                self.stream = Some(stream);
                self.send(&json!({ "type": "ready" })).await
            }
            Command::Finish => {
                let stream = self
                    .stream
                    .as_mut()
                    .ok_or(End::Refused("Start speech transcription before finishing."))?;
                let text = stream.finish().await?;
                self.send(&json!({ "type": "finished", "text": text }))
                    .await?;
                Err(End::Finished)
            }
        }
    }
}

/// Reads frames until the client is gone or has been silent for too long.
async fn listen(
    reader: &mut SplitStream<WebSocket>,
    frames: mpsc::Sender<Message>,
    mut answered: watch::Receiver<u64>,
) {
    let mut received = 0_u64;
    let mut silent_periods = 0;
    let mut waiting: Option<Message> = None;
    loop {
        let is_blocked = waiting.is_some();
        tokio::select! {
            frame = reader.next(), if !is_blocked => match frame {
                Some(Ok(frame @ (Message::Text(_) | Message::Binary(_)))) => {
                    received += 1;
                    silent_periods = 0;
                    waiting = Some(frame);
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            slot = frames.reserve(), if is_blocked => match (slot, waiting.take()) {
                (Ok(slot), Some(frame)) => slot.send(frame),
                _ => return,
            },
            changed = answered.changed() => {
                if changed.is_err() {
                    return;
                }
                silent_periods = 0;
            }
            () = tokio::time::sleep(IDLE) => {
                silent_periods += 1;
                if *answered.borrow() == received || silent_periods >= STALLED_PERIODS {
                    return;
                }
            }
        }
    }
}

async fn run(state: SharedState, socket: WebSocket) {
    let (writer, mut reader) = socket.split();
    let mut session = Session {
        state,
        writer,
        stream: None,
    };
    let (frames, mut received) = mpsc::channel(2);
    let (answers, answered) = watch::channel(0_u64);
    let work = async {
        while let Some(frame) = received.recv().await {
            if let Err(end) = session.receive(frame).await {
                return end;
            }
            answers.send_modify(|answered| *answered += 1);
        }
        End::Gone
    };
    // Whoever ends first ends the other, and with it the work on a frame nobody waits for.
    let end = tokio::select! {
        end = work => end,
        () = listen(&mut reader, frames, answered) => End::Gone,
    };
    let close = match end {
        End::Gone | End::Finished => Message::Close(Some(CloseFrame {
            code: 1000,
            reason: "".into(),
        })),
        End::Refused(message) => {
            let event = json!({ "type": "error", "message": message });
            if session.send(&event).await.is_err() {
                return;
            }
            Message::Close(Some(CloseFrame {
                code: 1008,
                reason: "Speech stream ended".into(),
            }))
        }
    };
    drop(session.stream);
    // A client that is gone may have left a full connection behind.
    let _ = tokio::time::timeout(IDLE, session.writer.send(close)).await;
    // Closing with unread audio would reset the connection, and the client would lose the end.
    while let Ok(Some(Ok(_))) = tokio::time::timeout(IDLE, reader.next()).await {}
}
