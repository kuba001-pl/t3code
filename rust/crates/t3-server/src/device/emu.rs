//! `vendor/serve-emu/ws`: the socket `stream.ts` opens for an Android device (`connectAndroid`).
//! Video goes out as SEMU packets: a 16-byte header (`SEMU`, version 1, a key-frame flag and a
//! big-endian microsecond timestamp) and one H.264 access unit in Annex B, which the panel feeds
//! to WebCodecs. Input comes in as JSON (`touch`, `key`, `text`, `back`, `home`, `recents`,
//! `power`) and `reset-video` asks for a key frame.
//!
//! Frames come from the device's live view and are encoded on demand by [`super::video`], one
//! encoder per socket. A new screen size restarts the encoder and sends
//! `{"type":"video-session"}` so the panel rebuilds its decoder from the next key frame.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use t3_devices::Button;

use super::input::{Gesture, InputQueue, Phase};
use super::live::{LiveFrame, LiveHub};
use super::video::{self, Encoder, is_key, next_unit};

const SEMU_MAGIC: u32 = 0x5345_4d55;
const SEMU_FLAG_KEY: u8 = 1;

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

async fn close(sink: &mut futures_util::stream::SplitSink<WebSocket, Message>, reason: String) {
    let _ = sink
        .send(Message::Close(Some(axum::extract::ws::CloseFrame {
            code: 1011,
            reason: reason.into(),
        })))
        .await;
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
                if encoder.as_ref().is_some_and(|e| !e.fits(&frame)) {
                    encoder = None;
                    let session = r#"{"type":"video-session"}"#;
                    if sink.send(Message::Text(session.into())).await.is_err() {
                        return;
                    }
                }
                if encoder.is_none() {
                    let Some(codec) = video::codec().await else {
                        close(
                            &mut sink,
                            "ffmpeg with an H.264 encoder is not installed".into(),
                        )
                        .await;
                        return;
                    };
                    match Encoder::start(&frame, codec) {
                        Ok(started) => encoder = Some(started),
                        Err(error) => {
                            close(&mut sink, format!("ffmpeg could not start: {error}")).await;
                            return;
                        }
                    }
                }
                if let Some(encoder) = &encoder {
                    encoder.feed(frame);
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
