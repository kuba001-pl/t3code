//! Plays one speech while the environment still makes it: the network fills a queue, a thread
//! decodes it at the wanted speed, and the clock says which moment of the speech is heard.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use t3_client::voice::Endpoint;

use crate::bridge::Pump;
use crate::preview::stretch::Stretch;
use crate::sound::Output;

/// Seconds that wait at the device: a new speed is heard this much later.
const AHEAD: f64 = 0.25;
const LOOK: Duration = Duration::from_millis(15);
/// How often a paused speech looks whether its device is still there.
const PAUSED_LOOK: Duration = Duration::from_secs(1);
/// What the device still holds when the queue is empty.
const DRAIN: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing is heard yet.
    Waiting,
    Playing,
    Finished,
    Failed,
    /// The environment no longer has the speech.
    Gone,
}

/// From here on, `out` seconds into what played, the speech runs at `speed` from `source`.
#[derive(Clone, Copy)]
struct Leg {
    out: f64,
    source: f64,
    speed: f64,
}

/// The moment of the speech that is heard `out` seconds into what played.
fn moment(legs: &[Leg], out: f64) -> f64 {
    let leg = legs.iter().rev().find(|leg| leg.out <= out);
    leg.or(legs.first())
        .map_or(0., |leg| leg.source + (out - leg.out).max(0.) * leg.speed)
}

struct Shared {
    /// Compressed sound that arrived; its end is an empty piece.
    arrived: Mutex<VecDeque<Vec<u8>>>,
    more: Condvar,
    /// The connection broke before the end.
    broken: AtomicBool,
    stopped: AtomicBool,
    player: Mutex<Player>,
}

struct Player {
    state: State,
    speed: f64,
    paused: bool,
    output: Option<Output>,
    legs: Vec<Leg>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    fn end(&self, state: State) {
        let mut player = lock(&self.player);
        if player.state != State::Gone {
            player.state = state;
        }
    }

    fn arrive(&self, bytes: Vec<u8>) {
        lock(&self.arrived).push_back(bytes);
        self.more.notify_one();
    }

    /// The thread's work: decodes and stretches what arrives, a little ahead of the device.
    fn run(self: &Arc<Self>, opens_at: f64) {
        let incoming = Incoming {
            shared: self.clone(),
            piece: io::Cursor::default(),
        };
        let Some(mut sound) = t3_preview::sound::Live::open(incoming, "mp3") else {
            return self.end(State::Failed);
        };
        let mut shape = (0, 0);
        let mut stretch = Stretch::new(1., 1, 1);
        let mut speed = 0.;
        // Seconds of the speech decoded, and of sound given to the device.
        let (mut read, mut given) = (0., 0.);
        while let Some(clip) = sound.next_clip() {
            if shape == (0, 0) {
                shape = (clip.rate, clip.channels);
                let Some(output) = Output::open(shape.0, shape.1) else {
                    return self.end(State::Failed);
                };
                let mut player = lock(&self.player);
                output.set_paused(player.paused);
                player.output = Some(output);
                player.state = State::Playing;
            }
            // A stream keeps the shape of its first frame.
            if shape != (clip.rate, clip.channels) {
                continue;
            }
            let seconds = |samples: usize| samples as f64 / f64::from(shape.0) / f64::from(shape.1);
            if !self.wait_for_room() {
                return;
            }
            let mut player = lock(&self.player);
            #[allow(clippy::float_cmp)]
            if player.speed != speed {
                let rest = stretch.push(&[], true);
                given += seconds(rest.len());
                player.push(&rest);
                speed = player.speed;
                stretch = Stretch::new(speed, shape.0, shape.1.into());
                player.legs.push(Leg {
                    out: given,
                    source: opens_at + read,
                    speed,
                });
            }
            let samples = stretch.push(&clip.samples, false);
            read += seconds(clip.samples.len());
            given += seconds(samples.len());
            player.push(&samples);
        }
        if shape == (0, 0) || self.broken.load(Ordering::Relaxed) {
            return self.end(State::Failed);
        }
        {
            let player = lock(&self.player);
            player.push(&stretch.push(&[], true));
            if let Some(output) = &player.output {
                output.complete();
            }
        }
        while !self.is_stopped() {
            let done = lock(&self.player)
                .output
                .as_ref()
                .is_none_or(|output| output.finished() || output.failed());
            if done {
                std::thread::sleep(DRAIN);
                return self.end(State::Finished);
            }
            std::thread::sleep(LOOK);
        }
    }

    /// Waits until the device wants more; false when nothing more is wanted at all.
    fn wait_for_room(&self) -> bool {
        while !self.is_stopped() {
            let paused = {
                let mut player = lock(&self.player);
                let output = player.output.as_ref();
                if output.is_some_and(Output::failed) {
                    // The device went away, as headphones do.
                    player.state = State::Failed;
                    return false;
                }
                if output.is_none_or(|output| output.waiting() < AHEAD) {
                    return true;
                }
                player.paused
            };
            let look = if paused { PAUSED_LOOK } else { LOOK };
            let arrived = lock(&self.arrived);
            if !self.is_stopped() {
                drop(self.more.wait_timeout(arrived, look));
            }
        }
        false
    }
}

impl Player {
    fn push(&self, samples: &[i16]) {
        if let Some(output) = &self.output {
            output.push(samples);
        }
    }
}

/// The arrived pieces as one stream, which waits for the next one.
struct Incoming {
    shared: Arc<Shared>,
    piece: io::Cursor<Vec<u8>>,
}

impl Read for Incoming {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let taken = self.piece.read(into)?;
        if taken > 0 || into.is_empty() {
            return Ok(taken);
        }
        let arrived = lock(&self.shared.arrived);
        let mut arrived = self
            .shared
            .more
            .wait_while(arrived, |arrived| {
                arrived.is_empty() && !self.shared.is_stopped()
            })
            .unwrap_or_else(PoisonError::into_inner);
        match arrived.front() {
            // The end stays at the front, for a reader that asks again.
            Some(piece) if piece.is_empty() => return Ok(0),
            None => return Ok(0),
            Some(_) => {}
        }
        self.piece = io::Cursor::new(arrived.pop_front().unwrap_or_default());
        drop(arrived);
        self.piece.read(into)
    }
}

/// One opened speech. Dropping it ends its sound, its thread and its connection.
pub struct Playback {
    shared: Arc<Shared>,
    _connection: Pump,
}

impl Playback {
    /// Opens the speech `token` names at `at` seconds.
    pub fn open(endpoint: Endpoint, token: String, at: f64, speed: f64, paused: bool) -> Self {
        let shared = Arc::new(Shared {
            arrived: Mutex::default(),
            more: Condvar::new(),
            broken: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            player: Mutex::new(Player {
                state: State::Waiting,
                speed,
                paused,
                output: None,
                legs: Vec::new(),
            }),
        });
        let filling = shared.clone();
        let connection = crate::bridge::spawn_task(async move {
            let from = Some(at).filter(|at| *at > 0.);
            let arrive = {
                let filling = filling.clone();
                move |bytes: Vec<u8>| {
                    if !bytes.is_empty() {
                        filling.arrive(bytes);
                    }
                    !filling.is_stopped()
                }
            };
            let ended = t3_client::voice::speech_audio(&endpoint, &token, from, arrive).await;
            if let Err(error) = ended {
                filling.broken.store(true, Ordering::Relaxed);
                if matches!(error, t3_client::voice::VoiceError::Refused { .. }) {
                    lock(&filling.player).state = State::Gone;
                }
            }
            filling.arrive(Vec::new());
        });
        let playing = shared.clone();
        let thread = std::thread::Builder::new().name("read-aloud".into());
        if thread
            .spawn(move || {
                playing.run(at);
                // The device closes here rather than on the main thread, where it takes a moment.
                let output = lock(&playing.player).output.take();
                drop(output);
            })
            .is_err()
        {
            shared.end(State::Failed);
        }
        Self {
            shared,
            _connection: connection,
        }
    }

    pub fn state(&self) -> State {
        lock(&self.shared.player).state
    }

    /// The moment of the speech that is heard now, in seconds.
    pub fn position(&self) -> f64 {
        let player = lock(&self.shared.player);
        let played = player.output.as_ref().map_or(0., Output::played);
        moment(&player.legs, played)
    }

    /// The mean square of what played since the last look.
    pub fn loudness(&self) -> f64 {
        let player = lock(&self.shared.player);
        player.output.as_ref().map_or(0., Output::loudness)
    }

    pub fn set_paused(&self, paused: bool) {
        let mut player = lock(&self.shared.player);
        player.paused = paused;
        if let Some(output) = &player.output {
            output.set_paused(paused);
        }
        self.shared.more.notify_all();
    }

    pub fn set_speed(&self, speed: f64) {
        lock(&self.shared.player).speed = speed;
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Relaxed);
        // Under the lock, so that a reader about to wait sees it.
        drop(lock(&self.shared.arrived));
        self.shared.more.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::{Leg, moment};

    #[test]
    fn the_clock_follows_a_change_of_speed() {
        let legs = [
            Leg {
                out: 0.,
                source: 4.,
                speed: 1.,
            },
            Leg {
                out: 2.,
                source: 6.,
                speed: 1.5,
            },
        ];
        let heard = [0., 1., 2., 4.].map(|out| moment(&legs, out));
        assert_eq!(heard, [4., 5., 6., 9.]);
        assert_eq!(moment(&[], 1.), 0.);
    }
}
