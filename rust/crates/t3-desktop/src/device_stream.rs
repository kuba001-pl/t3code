//! One device's live screen and input, over the server's device-hub routes (the same ones the
//! web panel uses): the AVCC stream's JPEG records for frames, and the serve-sim input socket for
//! touches, buttons and HID keys.
//!
//! Frames are decoded on the network runtime; only the newest one is handed to GPUI, which
//! repaints once per new frame. A still screen sends nothing and draws nothing. Dropping the
//! entity closes both connections, which stops the server's frame source.

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use gpui_kit::{Context, RenderImage, SharedString};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::bridge;

pub const HUB: &str = "api/device-hub/vendor";

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Connecting,
    Streaming,
    Failed(SharedString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Begin,
    Move,
    End,
}

/// What the input socket last said.
#[derive(Clone, Debug, Default, PartialEq)]
struct InputState {
    connected: bool,
    detail: Option<SharedString>,
}

pub struct DeviceStream {
    pub image: Option<Arc<RenderImage>>,
    pub status: Status,
    pub input_connected: bool,
    pub input_detail: Option<SharedString>,
    input: mpsc::UnboundedSender<Vec<u8>>,
    _tasks: Vec<bridge::Pump>,
    _ui: Vec<gpui_kit::Task<()>>,
}

fn hub_url(base: &Url, path: &str) -> Option<Url> {
    base.join(&format!("{HUB}/{path}")).ok()
}

impl DeviceStream {
    pub fn new(base: Url, token: String, device: String, cx: &mut Context<Self>) -> Self {
        let device_path = url_escape(&device);
        let (frames_tx, mut frames) =
            watch::channel::<Option<Result<Arc<RenderImage>, String>>>(None);
        let video = hub_url(
            &base,
            &format!("serve-sim/helper/{device_path}/stream.avcc"),
        );
        let video_task = bridge::spawn_task(read_video(video, token.clone(), frames_tx));

        let (input, input_rx) = mpsc::unbounded_channel();
        let (input_state_tx, mut input_state) = watch::channel(InputState::default());
        let mut ws = hub_url(&base, "serve-sim/helper/ws");
        if let Some(ws) = ws.as_mut() {
            ws.query_pairs_mut().append_pair("device", &device);
            let scheme = if ws.scheme() == "https" { "wss" } else { "ws" };
            let _ = ws.set_scheme(scheme);
        }
        let input_task = bridge::spawn_task(run_input(ws, token, input_rx, input_state_tx));

        let frames_ui = cx.spawn(async move |this, cx| {
            while frames.changed().await.is_ok() {
                let next = frames.borrow_and_update().clone();
                let alive = this.update(cx, |this, cx| {
                    match next {
                        Some(Ok(image)) => {
                            if let Some(old) = this.image.replace(image) {
                                cx.drop_image(old, None);
                            }
                            this.status = Status::Streaming;
                        }
                        Some(Err(error)) => this.status = Status::Failed(error.into()),
                        None => {}
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        let input_ui = cx.spawn(async move |this, cx| {
            while input_state.changed().await.is_ok() {
                let state = input_state.borrow_and_update().clone();
                let alive = this.update(cx, |this, cx| {
                    this.input_connected = state.connected;
                    this.input_detail = state.detail;
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            image: None,
            status: Status::Connecting,
            input_connected: false,
            input_detail: None,
            input,
            _tasks: vec![video_task, input_task],
            _ui: vec![frames_ui, input_ui],
        }
    }

    fn send(&self, tag: u8, payload: Value) {
        let mut bytes = vec![tag];
        bytes.extend_from_slice(payload.to_string().as_bytes());
        let _ = self.input.send(bytes);
    }

    /// Normalized 0..1 coordinates in the displayed frame.
    pub fn touch(&self, phase: Phase, x: f32, y: f32) {
        let phase = match phase {
            Phase::Begin => "begin",
            Phase::Move => "move",
            Phase::End => "end",
        };
        self.send(0x03, json!({"type": phase, "x": x, "y": y}));
    }

    /// `home`, `back`, `app_switcher` or `lock`.
    pub fn button(&self, name: &str) {
        self.send(0x04, json!({"button": name}));
    }

    pub fn key(&self, usage: u16, down: bool) {
        self.send(
            0x06,
            json!({"type": if down { "down" } else { "up" }, "usage": usage}),
        );
    }
}

fn url_escape(segment: &str) -> String {
    segment
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Reads AVCC records, decoding each JPEG "seed" into a BGRA image. Reconnects after a drop.
async fn read_video(
    url: Option<Url>,
    token: String,
    frames: watch::Sender<Option<Result<Arc<RenderImage>, String>>>,
) {
    let Some(url) = url else {
        let _ = frames.send(Some(Err("invalid server URL".into())));
        return;
    };
    let client = reqwest::Client::new();
    loop {
        let response = client.get(url.clone()).bearer_auth(&token).send().await;
        let mut response = match response {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                let status = response.status();
                let body: Value = response.json().await.unwrap_or(Value::Null);
                let message = body
                    .get("error")
                    .and_then(Value::as_str)
                    .map_or_else(|| format!("Stream failed (HTTP {status})."), str::to_owned);
                let _ = frames.send(Some(Err(message)));
                return;
            }
            Err(error) => {
                let _ = frames.send(Some(Err(format!("Stream failed: {error}"))));
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
        };
        let mut buffer: Vec<u8> = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            buffer.extend_from_slice(&chunk);
            let mut offset = 0;
            let mut newest: Option<(usize, usize)> = None;
            while buffer.len() - offset >= 4 {
                let len =
                    u32::from_be_bytes(buffer[offset..offset + 4].try_into().expect("4")) as usize;
                if buffer.len() - offset - 4 < len {
                    break;
                }
                if len >= 1 && buffer[offset + 4] == 4 {
                    newest = Some((offset + 5, offset + 4 + len));
                }
                offset += 4 + len;
            }
            // Only the newest whole frame in this read is worth decoding.
            if let Some((start, end)) = newest
                && let Some(image) = decode_jpeg(&buffer[start..end])
            {
                frames.send_replace(Some(Ok(image)));
            }
            buffer.drain(..offset);
            if frames.is_closed() {
                return;
            }
        }
        if frames.is_closed() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

fn decode_jpeg(jpeg: &[u8]) -> Option<Arc<RenderImage>> {
    let mut rgba = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .ok()?
        .into_rgba8();
    // GPUI's images are BGRA.
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

/// Keeps the input socket open (reconnecting after a drop) and forwards queued messages.
async fn run_input(
    url: Option<Url>,
    token: String,
    mut outgoing: mpsc::UnboundedReceiver<Vec<u8>>,
    state: watch::Sender<InputState>,
) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    let Some(url) = url else { return };
    loop {
        let Ok(mut request) = url.as_str().into_client_request() else {
            return;
        };
        if let Ok(value) = format!("Bearer {token}").parse() {
            request.headers_mut().insert("authorization", value);
        }
        let socket = match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => socket,
            Err(error) => {
                state.send_replace(InputState {
                    connected: false,
                    detail: Some(error.to_string().into()),
                });
                if state.is_closed() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
        };
        let (mut sink, mut stream) = socket.split();
        let mut unavailable = false;
        // `stream.ts`: a later 0x82 (the screen rotated) leaves an admitted socket admitted.
        let mut admitted = false;
        loop {
            tokio::select! {
                message = stream.next() => {
                    let Some(Ok(message)) = message else { break };
                    let Message::Binary(bytes) = message else { continue };
                    match bytes.first() {
                        Some(0x82) => {
                            let config: Value = serde_json::from_slice(&bytes[1..]).unwrap_or_default();
                            unavailable = config.get("inputUnavailable") == Some(&json!(true));
                            state.send_replace(InputState {
                                connected: admitted && !unavailable,
                                detail: unavailable.then(|| "Simulator input is unavailable".into()),
                            });
                        }
                        Some(0x83) => {
                            admitted = true;
                            state.send_replace(InputState {
                                connected: !unavailable,
                                detail: unavailable.then(|| "Simulator input is unavailable".into()),
                            });
                        }
                        _ => {}
                    }
                }
                next = outgoing.recv() => {
                    let Some(bytes) = next else { return };
                    if sink.send(Message::Binary(bytes.into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        state.send_replace(InputState {
            connected: false,
            detail: None,
        });
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// The HID usage (and whether Shift is needed) that types `c` on a US keyboard.
pub fn hid_usage_for_char(c: char) -> Option<(u16, bool)> {
    const DIGITS: &str = "1234567890";
    const SHIFTED_DIGITS: &str = "!@#$%^&*()";
    const PUNCT: &str = " -=[]\\\0;'`,./";
    const SHIFTED_PUNCT: &str = " _+{}|\0:\"~<>?";
    if c.is_ascii_lowercase() {
        return Some((0x04 + (c as u16 - 'a' as u16), false));
    }
    if c.is_ascii_uppercase() {
        return Some((0x04 + (c as u16 - 'A' as u16), true));
    }
    if let Some(i) = DIGITS.find(c) {
        return Some((0x1e + i as u16, false));
    }
    if let Some(i) = SHIFTED_DIGITS.find(c) {
        return Some((0x1e + i as u16, true));
    }
    if let Some(i) = PUNCT.find(c) {
        return Some((0x2c + i as u16, false));
    }
    SHIFTED_PUNCT.find(c).map(|i| (0x2c + i as u16, true))
}

/// The HID usage of a named key (`enter`, `backspace`, ...).
pub fn hid_usage_for_key(key: &str) -> Option<u16> {
    Some(match key {
        "enter" => 0x28,
        "escape" => 0x29,
        "backspace" => 0x2a,
        "tab" => 0x2b,
        "space" => 0x2c,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_characters_to_hid_usages() {
        assert_eq!(hid_usage_for_char('a'), Some((0x04, false)));
        assert_eq!(hid_usage_for_char('Z'), Some((0x1d, true)));
        assert_eq!(hid_usage_for_char('0'), Some((0x27, false)));
        assert_eq!(hid_usage_for_char('!'), Some((0x1e, true)));
        assert_eq!(hid_usage_for_char(' '), Some((0x2c, false)));
        assert_eq!(hid_usage_for_char('?'), Some((0x38, true)));
        assert_eq!(hid_usage_for_char('é'), None);
    }

    #[test]
    fn escapes_device_ids_in_paths() {
        assert_eq!(url_escape("emulator-5554"), "emulator-5554");
        assert_eq!(url_escape("a b/c"), "a%20b%2Fc");
    }
}
