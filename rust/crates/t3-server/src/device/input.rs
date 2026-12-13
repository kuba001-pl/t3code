//! Panel input for one device: touches become taps and swipes, HID keys become typed text, in
//! order, one backend call at a time. Keys that arrive together are typed in one call.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use t3_devices::{Button, DeviceBackend, Input, Swipe, Target, TouchPhase};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Begin,
    Move,
    End,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Gesture {
    /// Normalized 0..1 coordinates in the displayed frame.
    Touch {
        phase: Phase,
        x: f64,
        y: f64,
    },
    Button(Button),
    Key {
        down: bool,
        usage: u16,
    },
    /// Text typed as is (the Android socket's `text`).
    Text(String),
}

pub struct InputQueue {
    tx: mpsc::Sender<Gesture>,
    task: AbortHandle,
    /// The screen's size changed (it rotated): the next touch reads it again.
    resized: Arc<AtomicBool>,
}

impl Drop for InputQueue {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A touch that ends within this distance (a fraction of the screen) and time is a tap.
const TAP_SLOP: f64 = 0.02;
const LONG_PRESS: Duration = Duration::from_millis(500);
/// Gestures waiting for the backend. Each backend call takes tens of milliseconds, so a client
/// sending faster than that (pointer moves, a held key) fills this and the rest are dropped.
const QUEUE: usize = 64;

impl InputQueue {
    pub fn start(backend: Arc<dyn DeviceBackend>, device: String) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<Gesture>(QUEUE);
        let resized = Arc::new(AtomicBool::new(false));
        let worker_resized = resized.clone();
        let task = tokio::spawn(async move {
            let mut worker = Worker {
                backend,
                device,
                resized: worker_resized,
                size: None,
                touch: None,
                live_touch: None,
                shift: false,
                text: String::new(),
            };
            while let Some(gesture) = rx.recv().await {
                worker.handle(gesture).await;
                while let Ok(gesture) = rx.try_recv() {
                    worker.handle(gesture).await;
                }
                worker.flush_text().await;
            }
        });
        Arc::new(Self {
            tx,
            task: task.abort_handle(),
            resized,
        })
    }

    /// The screen's size changed; touches map onto the new size from now on.
    pub fn resized(&self) {
        self.resized.store(true, Ordering::Relaxed);
    }

    /// Queues a gesture, or drops it while the queue is full. A dropped move only loses a
    /// point the swipe passed through: a swipe runs from its begin to its end.
    pub fn send(&self, gesture: Gesture) {
        let _ = self.tx.try_send(gesture);
    }
}

struct Worker {
    backend: Arc<dyn DeviceBackend>,
    device: String,
    resized: Arc<AtomicBool>,
    size: Option<(f64, f64)>,
    touch: Option<(f64, f64, f64, f64, Instant)>,
    /// Whether the backend takes touches as they happen; unknown until the first touch.
    live_touch: Option<bool>,
    shift: bool,
    text: String,
}

impl Worker {
    async fn run(&self, input: Input) {
        if let Err(error) = self.backend.input(&self.device, &input).await {
            eprintln!("device input on {}: {error}", self.device);
        }
    }

    async fn size(&mut self) -> Option<(f64, f64)> {
        if self.resized.swap(false, Ordering::Relaxed) {
            self.size = None;
        }
        if self.size.is_none() {
            match self.backend.display_size(&self.device).await {
                Ok((w, h)) => self.size = Some((f64::from(w), f64::from(h))),
                Err(error) => eprintln!("device input on {}: {error}", self.device),
            }
        }
        self.size
    }

    async fn flush_text(&mut self) {
        if !self.text.is_empty() {
            let text = std::mem::take(&mut self.text);
            self.run(Input::Type { text, into: None }).await;
        }
    }

    async fn handle(&mut self, gesture: Gesture) {
        match gesture {
            Gesture::Key { down, usage } => {
                if matches!(usage, 0xe1 | 0xe5) {
                    self.shift = down;
                    return;
                }
                if !down {
                    return;
                }
                if let Some(c) = hid_char(usage, self.shift) {
                    self.text.push(c);
                    return;
                }
                let button = match usage {
                    0x28 => Button::Enter,
                    0x2a => Button::Backspace,
                    0x29 => Button::Back,
                    _ => return,
                };
                self.flush_text().await;
                self.run(Input::Press { button }).await;
            }
            Gesture::Text(text) => self.text.push_str(&text),
            Gesture::Button(button) => {
                self.flush_text().await;
                self.run(Input::Press { button }).await;
            }
            Gesture::Touch { phase, x, y } => {
                let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
                if self.live_touch != Some(false)
                    && let Some((w, h)) = self.size().await
                {
                    let live = match phase {
                        Phase::Begin => TouchPhase::Down,
                        Phase::Move => TouchPhase::Move,
                        Phase::End => TouchPhase::Up,
                    };
                    match self.backend.touch(&self.device, live, x * w, y * h).await {
                        Ok(true) => {
                            self.live_touch = Some(true);
                            return;
                        }
                        Ok(false) => self.live_touch = Some(false),
                        Err(error) => eprintln!("device touch on {}: {error}", self.device),
                    }
                }
                match (phase, self.touch) {
                    (Phase::Begin, _) => self.touch = Some((x, y, x, y, Instant::now())),
                    (Phase::Move, Some((x0, y0, _, _, t0))) => {
                        self.touch = Some((x0, y0, x, y, t0));
                    }
                    (Phase::End, Some((x0, y0, _, _, t0))) => {
                        self.touch = None;
                        self.flush_text().await;
                        let Some((w, h)) = self.size().await else {
                            return;
                        };
                        let held = t0.elapsed();
                        let moved = (x - x0).hypot(y - y0);
                        let input = if moved < TAP_SLOP && held < LONG_PRESS {
                            Input::Tap {
                                target: Target::Point { x: x * w, y: y * h },
                            }
                        } else {
                            let to = if moved < TAP_SLOP { (x0, y0) } else { (x, y) };
                            Input::Swipe {
                                swipe: Swipe::Line {
                                    from: (x0 * w, y0 * h),
                                    to: (to.0 * w, to.1 * h),
                                    ms: (held.as_millis() as u32).clamp(80, 3000),
                                },
                            }
                        };
                        self.run(input).await;
                    }
                    _ => {}
                }
            }
        }
    }
}

/// The character a US keyboard's HID usage types, if it types one.
fn hid_char(usage: u16, shift: bool) -> Option<char> {
    const DIGITS: &[u8] = b"1234567890";
    const SHIFTED_DIGITS: &[u8] = b"!@#$%^&*()";
    // 0x2c.. space - = [ ] \ (0x32 non-US #) ; ' ` , . /
    const PUNCT: &[u8] = b" -=[]\\\0;'`,./";
    const SHIFTED_PUNCT: &[u8] = b" _+{}|\0:\"~<>?";
    let byte = match usage {
        0x04..=0x1d => {
            let c = b'a' + (usage - 0x04) as u8;
            if shift { c.to_ascii_uppercase() } else { c }
        }
        0x1e..=0x27 => {
            let i = (usage - 0x1e) as usize;
            if shift { SHIFTED_DIGITS[i] } else { DIGITS[i] }
        }
        0x2c..=0x38 => {
            let i = (usage - 0x2c) as usize;
            if shift { SHIFTED_PUNCT[i] } else { PUNCT[i] }
        }
        _ => return None,
    };
    (byte != 0).then_some(byte as char)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_hid_usages_to_text() {
        assert_eq!(hid_char(0x04, false), Some('a'));
        assert_eq!(hid_char(0x04, true), Some('A'));
        assert_eq!(hid_char(0x1e, true), Some('!'));
        assert_eq!(hid_char(0x27, false), Some('0'));
        assert_eq!(hid_char(0x2c, false), Some(' '));
        assert_eq!(hid_char(0x38, true), Some('?'));
        assert_eq!(hid_char(0x32, false), None);
        assert_eq!(hid_char(0x28, false), None);
    }
}
