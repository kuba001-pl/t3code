//! Sound output: what plays the notification sounds and sound previews.
//!
//! `T3_AUDIO_DEVICE=null` plays into nothing, at the speed of a real device; test runs always
//! set it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

/// How often the null device takes samples.
const NULL_TICK: Duration = Duration::from_millis(20);
const OPEN_TIME: Duration = Duration::from_secs(3);

/// What the device takes samples from.
#[derive(Default)]
struct Queue {
    /// Interleaved, at the source's rate.
    samples: VecDeque<i16>,
    /// Where the device is between two of the source's frames.
    between: f64,
    volume: f32,
    /// Everything has been pushed.
    complete: bool,
    paused: bool,
    /// The squares of the samples played since someone last asked how loud they were.
    energy: f64,
    heard: usize,
}

struct Shared {
    rate: u32,
    channels: usize,
    queue: Mutex<Queue>,
    /// Source frames played since the queue was last cleared.
    played: AtomicU64,
    /// The device went away.
    failed: AtomicBool,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fills the device's buffer, resampling when it runs at another rate.
    fn render<T: SizedSample + FromSample<f32>>(&self, out: &mut [T], channels: usize, rate: u32) {
        let mut queue = self.queue();
        if channels == 0 || queue.paused {
            return;
        }
        let step = f64::from(self.rate) / f64::from(rate);
        let volume = queue.volume / 32768.;
        let mut played = 0;
        for frame in out.chunks_exact_mut(channels) {
            let held = queue.samples.len() / self.channels;
            if held == 0 {
                break;
            }
            let between = queue.between as f32;
            let sample = |side: usize| {
                let side = side.min(self.channels - 1);
                let first = f32::from(queue.samples[side]);
                let next = queue.samples.get(self.channels + side);
                let next = next.map_or(first, |next| f32::from(*next));
                (first + (next - first) * between) * volume
            };
            let first = f64::from(queue.samples[0]) / 32768.;
            if channels == 1 {
                frame[0] = T::from_sample((sample(0) + sample(1)) / 2.);
            } else {
                for (side, out) in frame.iter_mut().enumerate().take(2) {
                    *out = T::from_sample(sample(side));
                }
            }
            queue.energy += first * first;
            queue.heard += 1;
            queue.between += step;
            let whole = (queue.between as usize).min(held);
            queue.between = queue.between.fract();
            queue.samples.drain(..whole * self.channels);
            played += whole;
        }
        self.played.fetch_add(played as u64, Ordering::Relaxed);
    }
}

/// One playing sound and its place in the device's mix.
pub struct Output {
    shared: Arc<Shared>,
    /// `None` is the null device, whose thread ends with `shared`.
    _device: Option<cpal::Stream>,
}

impl Output {
    /// Opens the device; this can take a moment, so not on the main thread.
    pub fn open(rate: u32, channels: u16) -> Option<Self> {
        if rate == 0 || channels == 0 {
            return None;
        }
        let shared = Arc::new(Shared {
            rate,
            channels: usize::from(channels),
            queue: Mutex::new(Queue {
                volume: 1.,
                ..Queue::default()
            }),
            played: AtomicU64::new(0),
            failed: AtomicBool::new(false),
        });
        let device = if is_null() {
            play_into_nothing(&shared)?;
            None
        } else if let Some(stream) = stream(&shared) {
            Some(stream)
        } else {
            // Without a device a sound still runs, unheard, as in the browser.
            play_into_nothing(&shared)?;
            None
        };
        Some(Self {
            shared,
            _device: device,
        })
    }

    pub fn push(&self, samples: &[i16]) {
        self.shared.queue().samples.extend(samples);
    }

    /// Nothing more follows what was pushed.
    pub fn complete(&self) {
        self.shared.queue().complete = true;
    }

    /// Drops what waits, for a jump to another place.
    pub fn clear(&self) {
        let mut queue = self.shared.queue();
        queue.samples.clear();
        queue.between = 0.;
        queue.complete = false;
        self.shared.played.store(0, Ordering::Relaxed);
    }

    /// Holds the sound where it is; the device plays silence.
    pub fn set_paused(&self, paused: bool) {
        self.shared.queue().paused = paused;
    }

    /// The mean square of what played since the last look, of samples from -1 to 1.
    pub fn loudness(&self) -> f64 {
        let mut queue = self.shared.queue();
        let heard = std::mem::take(&mut queue.heard).max(1);
        std::mem::take(&mut queue.energy) / heard as f64
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared.queue().volume = volume;
    }

    /// Seconds played since the start or the last [`Output::clear`].
    pub fn played(&self) -> f64 {
        self.shared.played.load(Ordering::Relaxed) as f64 / f64::from(self.shared.rate)
    }

    /// Seconds that wait to be played.
    pub fn waiting(&self) -> f64 {
        let frames = self.shared.queue().samples.len() / self.shared.channels;
        frames as f64 / f64::from(self.shared.rate)
    }

    /// Everything was played.
    pub fn finished(&self) -> bool {
        let queue = self.shared.queue();
        queue.complete && queue.samples.is_empty()
    }

    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed)
    }
}

/// Whether sounds go nowhere and the microphone is a file, as in every test run.
pub fn is_null() -> bool {
    cfg!(test) || std::env::var_os("T3_AUDIO_DEVICE").is_some_and(|name| name == "null")
}

/// PulseAudio, which cpal prefers, buffers seconds of sound ahead; ALSA's plugin for it does not.
#[cfg(target_os = "linux")]
fn output_host() -> cpal::Host {
    cpal::host_from_id(cpal::HostId::Alsa).unwrap_or_else(|_| cpal::default_host())
}

#[cfg(not(target_os = "linux"))]
fn output_host() -> cpal::Host {
    cpal::default_host()
}

/// The default device, at the sound's own rate where it takes that.
fn stream(shared: &Arc<Shared>) -> Option<cpal::Stream> {
    let device = output_host().default_output_device()?;
    let wanted = |format| {
        let mut configs = device.supported_output_configs().ok()?;
        configs.find_map(|config| {
            (config.channels() == 2 && config.sample_format() == format)
                .then(|| config.try_with_sample_rate(shared.rate))
                .flatten()
        })
    };
    let config = wanted(SampleFormat::F32)
        .or_else(|| wanted(SampleFormat::I16))
        .or_else(|| device.default_output_config().ok())?;
    let format = config.sample_format();
    let config = config.config();
    match format {
        SampleFormat::F32 => typed_stream::<f32>(&device, config, shared),
        SampleFormat::I16 => typed_stream::<i16>(&device, config, shared),
        SampleFormat::I32 => typed_stream::<i32>(&device, config, shared),
        SampleFormat::U16 => typed_stream::<u16>(&device, config, shared),
        SampleFormat::U8 => typed_stream::<u8>(&device, config, shared),
        _ => None,
    }
}

fn typed_stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: &Arc<Shared>,
) -> Option<cpal::Stream> {
    let (channels, rate) = (usize::from(config.channels), config.sample_rate);
    let source = shared.clone();
    let failing = Arc::downgrade(shared);
    let stream = device
        .build_output_stream(
            config,
            move |out: &mut [T], _| source.render(out, channels, rate),
            move |error: cpal::Error| {
                if error.kind() == cpal::ErrorKind::DeviceNotAvailable
                    && let Some(shared) = failing.upgrade()
                {
                    shared.failed.store(true, Ordering::Relaxed);
                }
            },
            Some(OPEN_TIME),
        )
        .ok()?;
    stream.play().ok()?;
    Some(stream)
}

fn play_into_nothing(shared: &Arc<Shared>) -> Option<()> {
    const RATE: u32 = 48_000;
    let source: Weak<Shared> = Arc::downgrade(shared);
    let play = move || {
        let mut last = Instant::now();
        let mut out = Vec::new();
        loop {
            std::thread::sleep(NULL_TICK);
            let Some(shared) = source.upgrade() else {
                return;
            };
            let frames = (last.elapsed().as_secs_f64() * f64::from(RATE)) as usize;
            last += Duration::from_secs_f64(frames as f64 / f64::from(RATE));
            out.clear();
            out.resize(frames * 2, 0_f32);
            shared.render(&mut out, 2, RATE);
        }
    };
    let thread = std::thread::Builder::new().name("null-audio".into());
    thread.spawn(play).ok().map(drop)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alert {
    Completion,
    Input,
}

/// The alerts sounding now: a second one of the same kind waits for no one and is dropped.
static SOUNDING: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

/// `playNotificationSound`.
pub fn alert(alert: Alert) {
    let sounding = &SOUNDING[alert as usize];
    if sounding.swap(true, Ordering::AcqRel) {
        return;
    }
    let play = move || {
        let bytes: &'static [u8] = match alert {
            Alert::Completion => include_bytes!("../assets/sounds/notification-completion.mp3"),
            Alert::Input => include_bytes!("../assets/sounds/notification-input.mp3"),
        };
        if let Some(clip) = t3_preview::sound::clip(bytes)
            && let Some(output) = Output::open(clip.rate, clip.channels)
        {
            output.push(&clip.samples);
            output.complete();
            let length = clip.samples.len() as f64 / f64::from(clip.rate);
            let latest = Instant::now() + Duration::from_secs_f64(length + 2.);
            while !output.finished() && !output.failed() && Instant::now() < latest {
                std::thread::sleep(Duration::from_millis(50));
            }
            // What the device still holds.
            std::thread::sleep(Duration::from_millis(150));
        }
        sounding.store(false, Ordering::Release);
    };
    let thread = std::thread::Builder::new().name("alert".into());
    if thread.spawn(play).is_err() {
        sounding.store(false, Ordering::Release);
    }
}
