//! `vendor/serve-emu/ws`: the socket `stream.ts` opens for an Android device (`connectAndroid`).
//! Video goes out as SEMU packets: a 16-byte header (`SEMU`, version 1, a key-frame flag and a
//! big-endian microsecond timestamp) and one H.264 access unit in Annex B, which the panel feeds
//! to WebCodecs. Input comes in as JSON (`touch`, `key`, `text`, `back`, `home`, `recents`,
//! `power`) and `reset-video` asks for a key frame.
//!
//! Frames come from the device's live view and are encoded by `ffmpeg` (libx264, baseline, no
//! B-frames) on demand, one encoder per socket. A new screen size restarts the encoder and sends
//! `{"type":"video-session"}` so the panel rebuilds its decoder from the next key frame.

use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use t3_devices::Button;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

use super::input::{Gesture, InputQueue, Phase};
use super::live::{LiveFrame, LiveHub};

const SEMU_MAGIC: u32 = 0x5345_4d55;
const SEMU_FLAG_KEY: u8 = 1;
/// The encoder writes a frame in one go; output quiet this long ends the access unit.
const UNIT_QUIET: Duration = Duration::from_millis(12);

/// One SEMU packet.
pub fn semu_packet(unit: &[u8], key: bool, pts_us: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + unit.len());
    out.extend_from_slice(&SEMU_MAGIC.to_be_bytes());
    out.push(1);
    out.push(if key { SEMU_FLAG_KEY } else { 0 });
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&pts_us.to_be_bytes());
    out.extend_from_slice(unit);
    out
}

/// NAL unit types in an Annex B buffer.
fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        while i + 3 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                i += 3;
                return Some(data[i] & 0x1f);
            }
            i += 1;
        }
        None
    })
}

fn is_key(unit: &[u8]) -> bool {
    nal_types(unit).any(|t| t == 5)
}

/// Splits the encoder's Annex B output into access units at each access unit delimiter.
#[derive(Default)]
pub struct AccessUnits {
    buf: Vec<u8>,
}

impl AccessUnits {
    const AUD: [u8; 5] = [0, 0, 0, 1, 9];

    /// The units `chunk` completes.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut units = Vec::new();
        while let Some(start) = find(&self.buf, &Self::AUD, 0)
            && let Some(next) = find(&self.buf, &Self::AUD, start + Self::AUD.len())
        {
            units.push(self.buf[start..next].to_vec());
            self.buf.drain(..next);
        }
        units
    }

    /// The unit in progress, once the encoder has gone quiet.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        find(&self.buf, &Self::AUD, 0)?;
        Some(std::mem::take(&mut self.buf))
    }
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// What a client's text message asks for.
#[derive(Debug, PartialEq)]
pub enum Request {
    Input(Gesture),
    ResetVideo,
}

/// `connectAndroid`'s messages. Android key codes the device actions cannot press are dropped.
pub fn parse_request(text: &str) -> Option<Request> {
    let message: Value = serde_json::from_str(text).ok()?;
    let number = |key: &str| message.get(key).and_then(Value::as_f64);
    let gesture = match message.get("type")?.as_str()? {
        "reset-video" => return Some(Request::ResetVideo),
        "touch" => Gesture::Touch {
            phase: match message.get("action")?.as_str()? {
                "down" => Phase::Begin,
                "move" => Phase::Move,
                "up" => Phase::End,
                _ => return None,
            },
            x: number("x")?,
            y: number("y")?,
        },
        "text" => Gesture::Text(message.get("text")?.as_str()?.to_owned()),
        "key" => match number("keycode")? as u32 {
            66 => Gesture::Button(Button::Enter),
            67 => Gesture::Button(Button::Backspace),
            61 => Gesture::Text("\t".into()),
            _ => return None,
        },
        "back" => Gesture::Button(Button::Back),
        "home" => Gesture::Button(Button::Home),
        "recents" => Gesture::Button(Button::AppSwitcher),
        "power" => Gesture::Button(Button::Lock),
        _ => return None,
    };
    Some(Request::Input(gesture))
}

struct Encoder {
    size: (u32, u32),
    frames: watch::Sender<Option<Arc<Vec<u8>>>>,
    units: mpsc::Receiver<Vec<u8>>,
    _child: Child,
}

impl Encoder {
    fn start(width: u32, height: u32) -> std::io::Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-s"])
            .arg(format!("{width}x{height}"))
            .args(["-framerate", "60", "-i", "pipe:0"])
            .args(["-vf", "crop=trunc(iw/2)*2:trunc(ih/2)*2"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
            ])
            .args(["-profile:v", "baseline", "-pix_fmt", "yuv420p", "-g", "600"])
            .args(["-x264-params", "aud=1:repeat-headers=1"])
            .args(["-f", "h264", "-flush_packets", "1", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let (frames, mut latest) = watch::channel::<Option<Arc<Vec<u8>>>>(None);
        tokio::spawn(async move {
            while latest.changed().await.is_ok() {
                let frame = latest.borrow_and_update().clone();
                if let Some(frame) = frame
                    && stdin.write_all(&frame).await.is_err()
                {
                    return;
                }
            }
        });
        let (tx, units) = mpsc::channel(8);
        tokio::spawn(async move {
            let mut splitter = AccessUnits::default();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let read = tokio::time::timeout(UNIT_QUIET, stdout.read(&mut chunk)).await;
                let ready = match read {
                    Ok(Ok(0) | Err(_)) => return,
                    Ok(Ok(n)) => splitter.push(&chunk[..n]),
                    Err(_) => splitter.flush().into_iter().collect(),
                };
                for unit in ready {
                    if tx.send(unit).await.is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Self {
            size: (width, height),
            frames,
            units,
            _child: child,
        })
    }
}

async fn next_unit(encoder: &mut Option<Encoder>) -> Option<Vec<u8>> {
    match encoder {
        Some(encoder) => encoder.units.recv().await,
        None => std::future::pending().await,
    }
}

fn decode(frame: &LiveFrame) -> Option<(u32, u32, Vec<u8>)> {
    let image = image::load_from_memory_with_format(&frame.jpeg, image::ImageFormat::Jpeg)
        .ok()?
        .into_rgb8();
    let (width, height) = image.dimensions();
    Some((width, height, image.into_raw()))
}

/// Serves one socket until the client leaves. `input` is `None` for a viewer that may not
/// operate the device, or a `video=0` socket's video is skipped.
pub async fn serve(
    socket: WebSocket,
    hub: Arc<LiveHub>,
    input: Option<Arc<InputQueue>>,
    video: bool,
) {
    let (mut sink, mut stream) = socket.split();
    let mut frames = hub.state();
    let started = Instant::now();
    let mut encoder: Option<Encoder> = None;
    let mut fed: Option<Arc<LiveFrame>> = None;
    loop {
        if video {
            let current = frames.borrow_and_update().frame.clone();
            if let Some(frame) = current
                && !fed.as_ref().is_some_and(|f| Arc::ptr_eq(f, &frame))
            {
                fed = Some(frame.clone());
                let decoded = tokio::task::spawn_blocking(move || decode(&frame))
                    .await
                    .ok()
                    .flatten();
                if let Some((width, height, rgb)) = decoded {
                    if encoder.as_ref().is_some_and(|e| e.size != (width, height)) {
                        encoder = None;
                        let session = r#"{"type":"video-session"}"#;
                        if sink.send(Message::Text(session.into())).await.is_err() {
                            return;
                        }
                    }
                    if encoder.is_none() {
                        match Encoder::start(width, height) {
                            Ok(started) => encoder = Some(started),
                            Err(error) => {
                                let reason = format!("ffmpeg could not start: {error}");
                                let _ = sink
                                    .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                                        code: 1011,
                                        reason: reason.into(),
                                    })))
                                    .await;
                                return;
                            }
                        }
                    }
                    if let Some(encoder) = &encoder {
                        encoder.frames.send_replace(Some(Arc::new(rgb)));
                    }
                }
            }
        }
        tokio::select! {
            message = stream.next() => match message {
                Some(Ok(Message::Text(text))) => match parse_request(&text) {
                    Some(Request::Input(gesture)) => {
                        if let Some(input) = &input {
                            input.send(gesture);
                        }
                    }
                    // A fresh encoder starts on a key frame; the current screen is fed again.
                    Some(Request::ResetVideo) => {
                        encoder = None;
                        fed = None;
                    }
                    None => {}
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            changed = frames.changed(), if video => {
                if changed.is_err() {
                    return;
                }
            }
            unit = next_unit(&mut encoder) => {
                let Some(unit) = unit else {
                    encoder = None;
                    fed = None;
                    continue;
                };
                let pts = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                let packet = semu_packet(&unit, is_key(&unit), pts);
                if sink.send(Message::Binary(packet.into())).await.is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_access_units_as_semu_packets() {
        let unit = [0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x65, 0xaa];
        let packet = semu_packet(&unit, is_key(&unit), 0x0102);
        assert_eq!(&packet[..4], b"SEMU");
        assert_eq!(packet[4], 1);
        assert_eq!(packet[5], SEMU_FLAG_KEY);
        assert_eq!(&packet[8..16], &0x0102u64.to_be_bytes());
        assert_eq!(&packet[16..], &unit);
        assert!(!is_key(&[0, 0, 0, 1, 9, 0xf0, 0, 0, 0, 1, 0x41, 0xaa]));
    }

    #[test]
    fn splits_the_stream_at_access_unit_delimiters() {
        let mut units = AccessUnits::default();
        let first = [
            0, 0, 0, 1, 9, 0x10, 0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x65, 2,
        ];
        let second = [0, 0, 0, 1, 9, 0x30, 0, 0, 0, 1, 0x41, 3];
        assert!(units.push(&first[..7]).is_empty());
        assert!(units.push(&first[7..]).is_empty());
        assert_eq!(units.push(&second), vec![first.to_vec()]);
        assert_eq!(units.flush(), Some(second.to_vec()));
        assert_eq!(units.flush(), None);
    }

    #[test]
    fn reads_the_panels_android_messages() {
        assert_eq!(
            parse_request(r#"{"type":"touch","action":"down","x":0.25,"y":0.5}"#),
            Some(Request::Input(Gesture::Touch {
                phase: Phase::Begin,
                x: 0.25,
                y: 0.5
            }))
        );
        assert_eq!(
            parse_request(r#"{"type":"text","text":"hi"}"#),
            Some(Request::Input(Gesture::Text("hi".into())))
        );
        assert_eq!(
            parse_request(r#"{"type":"key","keycode":66}"#),
            Some(Request::Input(Gesture::Button(Button::Enter)))
        );
        assert_eq!(
            parse_request(r#"{"type":"recents"}"#),
            Some(Request::Input(Gesture::Button(Button::AppSwitcher)))
        );
        assert_eq!(
            parse_request(r#"{"type":"reset-video","ack":false}"#),
            Some(Request::ResetVideo)
        );
        assert_eq!(parse_request(r#"{"type":"key","keycode":19}"#), None);
        assert_eq!(parse_request("nope"), None);
    }
}
