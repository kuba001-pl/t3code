//! The voice endpoints of a T3 server (`client-runtime/src/voice-input/{environment,stream}.ts`):
//! plain requests under `/api/voice`, and the live transcription socket `/ws/voice`.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::http::endpoint;

/// What an ordinary request may take, and one that transcribes or downloads.
pub const SHORT: Duration = Duration::from_secs(30);
pub const CLOUD: Duration = Duration::from_secs(130);
pub const LONG: Duration = Duration::from_secs(30 * 60);

const STREAM_TIMEOUT: Duration = Duration::from_secs(120);
/// One second of 32-bit samples.
const STREAM_MAX_CHUNK: usize = 16_000 * 4;
/// Set on the options' length when the samples after them are 16-bit.
const PCM16_FLAG: u32 = 0x8000_0000;

/// The address of a server with the token paired at it.
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    pub base: Url,
    pub token: String,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum VoiceError {
    /// The server refused, with its tagged error where it sent one.
    #[error("{}", .body["message"].as_str().map_or_else(|| format!("HTTP {status}"), str::to_owned))]
    Refused { status: u16, body: Value },
    #[error("{0}")]
    Transport(String),
    #[error("The request timed out.")]
    TimedOut,
}

impl VoiceError {
    /// The server's error when it is a `tag`.
    pub fn tagged(&self, tag: &str) -> Option<&Value> {
        match self {
            Self::Refused { body, .. } if body["_tag"] == tag => Some(body),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for VoiceError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::TimedOut
        } else {
            Self::Transport(error.to_string())
        }
    }
}

pub enum Body {
    None,
    Json(Value),
    Bytes(Vec<u8>),
}

/// Sends one request. Audio and credentials never follow a redirect to another host.
pub async fn request(
    endpoint: &Endpoint,
    method: Method,
    path: &str,
    query: &[(&str, &str)],
    body: Body,
    limit: Duration,
) -> Result<Value, VoiceError> {
    let mut url = self::endpoint(&endpoint.base, path)
        .map_err(|error| VoiceError::Transport(error.to_string()))?;
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    let client = crate::http::direct_client();
    let mut request = client
        .request(method, url)
        .bearer_auth(&endpoint.token)
        .timeout(limit);
    request = match body {
        Body::None => request,
        Body::Json(body) => request.json(&body),
        Body::Bytes(bytes) => request
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(bytes),
    };
    let response = request.send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.is_success() {
        Ok(body)
    } else {
        Err(VoiceError::Refused {
            status: status.as_u16(),
            body,
        })
    }
}

pub async fn get(endpoint: &Endpoint, path: &str) -> Result<Value, VoiceError> {
    request(endpoint, Method::GET, path, &[], Body::None, SHORT).await
}

pub async fn post(
    endpoint: &Endpoint,
    path: &str,
    body: Value,
    limit: Duration,
) -> Result<Value, VoiceError> {
    request(endpoint, Method::POST, path, &[], Body::Json(body), limit).await
}

/// The audio of a started speech, from its start or from `at` seconds, as it is made. The token
/// is its credential.
pub async fn speech_audio(
    endpoint: &Endpoint,
    token: &str,
    at: Option<f64>,
    mut on_bytes: impl FnMut(Vec<u8>) -> bool + Send,
) -> Result<(), VoiceError> {
    let mut url = self::endpoint(&endpoint.base, "/api/voice/synthesis/audio")
        .map_err(|error| VoiceError::Transport(error.to_string()))?;
    url.query_pairs_mut().append_pair("token", token);
    if let Some(at) = at {
        url.query_pairs_mut().append_pair("at", &at.to_string());
    }
    let mut response = crate::http::direct_client().get(url).send().await?;
    if !response.status().is_success() {
        return Err(VoiceError::Refused {
            status: response.status().as_u16(),
            body: Value::Null,
        });
    }
    while let Some(bytes) = response.chunk().await? {
        if !on_bytes(bytes.to_vec()) {
            break;
        }
    }
    Ok(())
}

/// `encodeSpeechPcm16`.
pub fn pcm16(samples: &[f32]) -> Vec<u8> {
    let encode = |sample: &f32| {
        let sample = sample.clamp(-1., 1.);
        let scaled = sample * if sample < 0. { 32768. } else { 32767. };
        // `Math.round`, which takes halves up.
        ((scaled + 0.5).floor() as i16).to_le_bytes()
    };
    samples.iter().flat_map(encode).collect()
}

fn encoded(samples: &[f32], narrow: bool) -> Vec<u8> {
    if narrow {
        pcm16(samples)
    } else {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }
}

/// `encodeSpeechPcmRequest`: the options' length, the options, then the samples.
pub fn recording(samples: &[f32], options: &Value, narrow: bool) -> Vec<u8> {
    let options = options.to_string().into_bytes();
    let flag = if narrow { PCM16_FLAG } else { 0 };
    let length = u32::try_from(options.len()).unwrap_or(u32::MAX >> 1);
    let mut body = (length | flag).to_le_bytes().to_vec();
    body.extend(options);
    body.extend(encoded(samples, narrow));
    body
}

/// What the recorder hands to a live transcription.
#[derive(Debug)]
pub enum Feed {
    Samples(Vec<f32>),
    /// Everything was said; the transcript is wanted.
    Finish,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct LiveText {
    pub committed: String,
    pub tentative: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamFailure {
    /// The server's own words.
    Server(String),
    NoAnswer,
    Closed,
    Connect,
    Unexpected,
    Invalid,
    Send,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StreamEvent {
    Ready,
    Update {
        revision: i64,
        text: Option<LiveText>,
    },
    Finished {
        text: String,
    },
    Error {
        message: String,
    },
}

/// `getEnvironmentSpeechStreamUrl`: a socket address with a ticket that opens it once.
pub async fn stream_url(endpoint: &Endpoint) -> Result<Url, VoiceError> {
    let path = "/api/auth/websocket-ticket/media";
    let answer = post(endpoint, path, json!({}), SHORT).await?;
    let ticket = answer["ticket"].as_str().unwrap_or_default();
    let invalid = |error: url::ParseError| VoiceError::Transport(error.to_string());
    let mut url = self::endpoint(&endpoint.base, "/ws/voice").map_err(invalid)?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    let _ = url.set_scheme(scheme);
    url.query_pairs_mut().append_pair("wsTicket", ticket);
    Ok(url)
}

/// `openSpeechStream`: sends the samples while at most two chunks wait for their answer, and
/// returns the transcript. Dropping it closes the socket.
pub async fn stream(
    url: Url,
    start: Value,
    mut feed: mpsc::UnboundedReceiver<Feed>,
    mut on_text: impl FnMut(LiveText) + Send,
) -> Result<String, StreamFailure> {
    let narrow = start["audioEncoding"] == "pcm16";
    let opened = timeout(
        STREAM_TIMEOUT,
        tokio_tungstenite::connect_async(url.as_str()),
    );
    let (mut socket, _) = opened
        .await
        .map_err(|_| StreamFailure::NoAnswer)?
        .map_err(|_| StreamFailure::Connect)?;
    let send = |_| StreamFailure::Send;
    socket
        .send(Message::text(start.to_string()))
        .await
        .map_err(send)?;

    let mut queue: VecDeque<Vec<u8>> = VecDeque::new();
    let (mut ready, mut finishing, mut finish_sent, mut fed) = (false, false, false, true);
    let mut in_flight = 0;
    let mut last_revision = -1;
    let mut deadline = tokio::time::Instant::now() + STREAM_TIMEOUT;
    loop {
        if ready && !finish_sent {
            while in_flight < 2
                && let Some(chunk) = queue.pop_front()
            {
                in_flight += 1;
                socket
                    .send(Message::binary(chunk))
                    .await
                    .map_err(|_| StreamFailure::Send)?;
                deadline = tokio::time::Instant::now() + STREAM_TIMEOUT;
            }
            // The server takes frames in order, so the end follows the last samples at once.
            if finishing && queue.is_empty() {
                finish_sent = true;
                let finish = Message::text(json!({"type": "finish"}).to_string());
                socket.send(finish).await.map_err(|_| StreamFailure::Send)?;
                deadline = tokio::time::Instant::now() + STREAM_TIMEOUT;
            }
        }
        // Between two answers nothing is owed, however long the speaker pauses.
        let owed = !ready || in_flight > 0 || finish_sent;
        let message = tokio::select! {
            next = feed.recv(), if fed => {
                match next {
                    Some(Feed::Samples(samples)) => enqueue(&mut queue, encoded(&samples, narrow)),
                    Some(Feed::Finish) => {
                        finishing = true;
                        fed = false;
                    }
                    None => fed = false,
                }
                continue;
            }
            () = tokio::time::sleep_until(deadline), if owed => return Err(StreamFailure::NoAnswer),
            message = socket.next() => message,
        };
        let text = match message {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            Some(Ok(Message::Binary(_) | Message::Frame(_))) => return Err(StreamFailure::Invalid),
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(StreamFailure::Closed),
        };
        match serde_json::from_str(&text).map_err(|_| StreamFailure::Invalid)? {
            StreamEvent::Ready if !ready => ready = true,
            StreamEvent::Update { revision, text }
                if in_flight > 0 && revision >= last_revision =>
            {
                last_revision = revision;
                in_flight -= 1;
                deadline = tokio::time::Instant::now() + STREAM_TIMEOUT;
                if let Some(text) = text {
                    on_text(text);
                }
            }
            StreamEvent::Finished { text } if finish_sent => {
                let _ = socket.close(None).await;
                return Ok(text);
            }
            StreamEvent::Error { message } => return Err(StreamFailure::Server(message)),
            _ => return Err(StreamFailure::Unexpected),
        }
    }
}

/// Fills the last chunk that waits before it starts another.
fn enqueue(queue: &mut VecDeque<Vec<u8>>, bytes: Vec<u8>) {
    let mut rest = bytes.as_slice();
    if let Some(tail) = queue.back_mut() {
        let room = STREAM_MAX_CHUNK.saturating_sub(tail.len()).min(rest.len());
        tail.extend_from_slice(&rest[..room]);
        rest = &rest[room..];
    }
    queue.extend(rest.chunks(STREAM_MAX_CHUNK).map(<[u8]>::to_vec));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recorder can say all there is before the server is ready: everything still arrives,
    /// two chunks at a time, with the end after the last.
    #[tokio::test]
    async fn a_live_transcription_waits_for_the_servers_answers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let start = socket.next().await.unwrap().unwrap().into_text().unwrap();
            assert!(start.contains("pcm16"));
            let send = |value: Value| Message::text(value.to_string());
            socket.send(send(json!({"type": "ready"}))).await.unwrap();
            let mut sizes = Vec::new();
            for revision in 0.. {
                match socket.next().await.unwrap().unwrap() {
                    Message::Binary(chunk) => sizes.push(chunk.len()),
                    _ => break,
                }
                // Nothing more comes until an answer.
                if sizes.len() == 2 {
                    let early = timeout(Duration::from_millis(50), socket.next()).await;
                    assert!(early.is_err());
                }
                let text = json!({"committed": "a", "tentative": sizes.len().to_string()});
                let update = json!({"type": "update", "revision": revision, "text": text});
                if sizes.len() >= 2 {
                    socket.send(send(update.clone())).await.unwrap();
                }
                if sizes.len() == 2 {
                    socket.send(send(update)).await.unwrap();
                }
            }
            let finished = json!({"type": "finished", "text": "all of it"});
            socket.send(send(finished)).await.unwrap();
            sizes
        });
        let (samples, feed) = mpsc::unbounded_channel();
        for _ in 0..50 {
            samples.send(Feed::Samples(vec![0.5; 1600])).unwrap();
        }
        samples.send(Feed::Finish).unwrap();
        let url = Url::parse(&format!("ws://{address}/ws/voice")).unwrap();
        let start = json!({"type": "start", "audioEncoding": "pcm16"});
        let mut heard = Vec::new();
        let text = stream(url, start, feed, |text| heard.push(text.tentative)).await;
        assert_eq!(text.as_deref(), Ok("all of it"));
        let sizes = server.await.unwrap();
        assert_eq!(sizes.iter().sum::<usize>(), 50 * 1600 * 2);
        assert!(sizes.iter().all(|size| *size <= STREAM_MAX_CHUNK));
        assert_eq!(heard.len(), sizes.len());
    }
}
