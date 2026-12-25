//! What plays a sound file: the worker decodes it a second at a time, ahead of the device.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{AppContext as _, Context, EventEmitter, Task};
use t3_preview::protocol::{Kind, Reply, Request};

use super::stretch::Stretch;
use super::worker::{OPEN_TIME, REQUEST_TIME, Worker};
use crate::sound::Output;

/// How many seconds wait at the device.
const AHEAD: f64 = 2.;
/// `timeupdate`: how often the position on screen moves.
const TICK: Duration = Duration::from_millis(250);

/// A file that was opened as a sound.
#[derive(Clone)]
pub struct Sound {
    pub name: String,
    pub bytes: Arc<[u8]>,
    /// In seconds.
    pub duration: f64,
    pub rate: u32,
    pub channels: u16,
}

impl Sound {
    /// Opens a file in a worker, which is given back for the first play.
    pub async fn open(name: String, bytes: Arc<[u8]>) -> Option<(Self, Rc<Worker>)> {
        let worker = Rc::new(Worker::start());
        let request = Request::Open {
            kind: Kind::Sound,
            name: name.clone(),
        };
        let answer = worker.ask(request, bytes.clone(), OPEN_TIME).await;
        let Ok((
            Reply::Sound {
                duration,
                rate,
                channels,
            },
            _,
        )) = answer
        else {
            return None;
        };
        let sound = Self {
            name,
            bytes,
            duration,
            rate,
            channels,
        };
        Some((sound, worker))
    }
}

/// The sound stopped because it could not be decoded any further.
pub struct Failed;

pub struct Player {
    sound: Sound,
    /// Only while it plays or was just opened: a process for each sound in a thread is too many.
    worker: Option<Rc<Worker>>,
    /// Only while it plays, so that a paused sound holds no device.
    output: Option<Output>,
    /// Where the output's clock started in the sound.
    from: f64,
    speed: f64,
    volume: f32,
    muted: bool,
    playing: bool,
    task: Task<()>,
}

impl EventEmitter<Failed> for Player {}

impl Player {
    pub fn new(sound: Sound, worker: Rc<Worker>) -> Self {
        Self {
            sound,
            worker: Some(worker),
            output: None,
            from: 0.,
            speed: 1.,
            volume: 1.,
            muted: false,
            playing: false,
            task: Task::ready(()),
        }
    }

    /// Lets go of the worker it was opened with; a play starts another.
    pub fn rest(&mut self) {
        self.worker = None;
    }

    pub fn duration(&self) -> f64 {
        self.sound.duration
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn position(&self) -> f64 {
        let played = self.output.as_ref().map_or(0., Output::played);
        (self.from + played * self.speed).min(self.sound.duration)
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// What is heard: nothing while muted.
    pub fn volume(&self) -> f32 {
        if self.muted { 0. } else { self.volume }
    }

    pub fn toggle(&mut self, cx: &mut Context<Self>) {
        if self.playing {
            self.stop(self.position(), cx);
        } else {
            if self.from >= self.sound.duration {
                self.from = 0.;
            }
            self.playing = true;
            crate::read_aloud::pause_for_media(cx);
            self.run(cx);
        }
        cx.notify();
    }

    pub fn seek(&mut self, to: f64, cx: &mut Context<Self>) {
        self.from = to.clamp(0., self.sound.duration);
        if self.playing {
            self.run(cx);
        }
        cx.notify();
    }

    pub fn set_speed(&mut self, speed: f64, cx: &mut Context<Self>) {
        let at = self.position();
        self.speed = speed;
        self.from = at;
        if self.playing {
            self.run(cx);
        }
        cx.notify();
    }

    pub fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.volume = volume.clamp(0., 1.);
        self.muted = false;
        self.heard(cx);
    }

    pub fn toggle_muted(&mut self, cx: &mut Context<Self>) {
        self.muted = self.volume() > 0.;
        if !self.muted && self.volume <= 0. {
            self.volume = 1.;
        }
        self.heard(cx);
    }

    fn heard(&self, cx: &mut Context<Self>) {
        if let Some(output) = &self.output {
            output.set_volume(self.volume());
        }
        cx.notify();
    }

    fn stop(&mut self, at: f64, cx: &Context<Self>) {
        self.from = at;
        self.playing = false;
        self.task = Task::ready(());
        self.worker = None;
        if let Some(output) = self.output.take() {
            // Closing a device can take a moment.
            cx.background_spawn(async move { drop(output) }).detach();
        }
    }

    /// Plays from `self.from` on.
    fn run(&mut self, cx: &mut Context<Self>) {
        if let Some(output) = &self.output {
            output.clear();
        }
        let fresh = self.worker.is_none().then(|| self.sound.clone());
        let worker = self.worker.get_or_insert_with(|| Rc::new(Worker::start()));
        let worker = worker.clone();
        let (rate, channels) = (self.sound.rate, self.sound.channels);
        let closed = self.output.is_none();
        let mut stretch = Stretch::new(self.speed, rate, channels.into());
        let mut from = Some(self.from);
        self.task = cx.spawn(async move |this, cx| {
            if let Some(sound) = fresh {
                let (kind, name) = (Kind::Sound, sound.name);
                let open = worker.ask(Request::Open { kind, name }, sound.bytes, OPEN_TIME);
                if !matches!(open.await, Ok((Reply::Sound { .. }, _))) {
                    let _ = this.update(cx, Self::broke);
                    return;
                }
            }
            if closed {
                let open = async move { Output::open(rate, channels) };
                let output = cx.background_spawn(open).await;
                let _ = this.update(cx, |this, cx| {
                    this.output = output;
                    this.heard(cx);
                });
            }
            let mut complete = false;
            loop {
                let waiting = this.read_with(cx, |this, _| {
                    let output = this.output.as_ref().filter(|output| !output.failed());
                    output.map(Output::waiting)
                });
                let Ok(Some(waiting)) = waiting else {
                    // The device went away, as headphones do.
                    let _ = this.update(cx, |this, cx| {
                        let at = this.position();
                        this.stop(at, cx);
                        cx.notify();
                    });
                    return;
                };
                if !complete && waiting < AHEAD {
                    let request = Request::Samples { from: from.take() };
                    let answer = worker.ask(request, Arc::default(), REQUEST_TIME).await;
                    let Ok((Reply::Samples { last, .. }, bytes)) = answer else {
                        let _ = this.update(cx, Self::broke);
                        return;
                    };
                    let (samples, _) = bytes.as_chunks::<2>();
                    let samples = samples.iter().map(|pair| i16::from_le_bytes(*pair));
                    let samples = stretch.push(&samples.collect::<Vec<_>>(), last);
                    complete = last;
                    let _ = this.update(cx, |this, _| {
                        if let Some(output) = &this.output {
                            output.push(&samples);
                            if last {
                                output.complete();
                            }
                        }
                    });
                    continue;
                }
                cx.background_executor().timer(TICK).await;
                let ended = this.update(cx, |this, cx| {
                    let ended = this.output.as_ref().is_some_and(Output::finished);
                    if ended {
                        this.stop(this.sound.duration, cx);
                    }
                    cx.notify();
                    ended
                });
                if !matches!(ended, Ok(false)) {
                    return;
                }
            }
        });
    }

    fn broke(&mut self, cx: &mut Context<Self>) {
        self.stop(self.position(), cx);
        cx.emit(Failed);
        cx.notify();
    }
}
