//! Recording (`browserPcmCapture.ts`, `pcmWorklet.ts`, `pcmResampler.ts`): 16 kHz mono samples
//! and the level meter, from a microphone or, where sound is off (`sound::is_null`), from the
//! file `T3_AUDIO_INPUT` names. No device opens before someone starts a recording.

use std::sync::mpsc as threads;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{ErrorKind, FromSample, Sample as _, SampleFormat, SizedSample};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::sound;

const RATE: u32 = 16_000;
/// 100 ms: a shorter chunk reaches the recognizer sooner.
const CHUNK: usize = 1_600;
const OPEN_TIME: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum Heard {
    /// How loud it is now, from 0 to 1, twenty times a second.
    Level(f32),
    Samples(Vec<f32>),
    /// The recording ended as asked; nothing follows.
    Ended,
    Lost(Loss),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    Disconnected,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    Blocked,
    Missing,
    Failed,
}

enum Raw {
    Samples(Vec<f32>),
    Lost(Loss),
    Stop,
    Abort,
}

/// An open microphone; dropping it closes the device.
pub struct Microphone(threads::Sender<Raw>);

impl Microphone {
    /// What was heard until now still arrives, then [`Heard::Ended`].
    pub fn stop(&self) {
        let _ = self.0.send(Raw::Stop);
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = self.0.send(Raw::Abort);
    }
}

pub type Opened = Result<(Microphone, mpsc::UnboundedReceiver<Heard>), OpenError>;

/// Opens the microphone `id`, or the system's own for an empty id or one that is gone, and
/// records from then on. `transcribes` is off for a mere meter.
pub fn open(id: String, transcribes: bool) -> oneshot::Receiver<Opened> {
    let (opened, answer) = oneshot::channel();
    let record = move || {
        let (raw, blocks) = threads::channel();
        let (heard, listener) = mpsc::unbounded_channel();
        let source = if sound::is_null() {
            file_source(raw.clone()).map(|rate| (rate, None))
        } else {
            device_source(&id, &raw).map(|(rate, stream)| (rate, Some(stream)))
        };
        match source {
            Ok((rate, stream)) => {
                if opened.send(Ok((Microphone(raw), listener))).is_ok() {
                    listen(rate, &blocks, &heard, transcribes);
                }
                drop(stream);
            }
            Err(error) => {
                let _ = opened.send(Err(error));
            }
        }
    };
    let _ = std::thread::Builder::new()
        .name("microphone".into())
        .spawn(record);
    answer
}

fn listen(
    rate: u32,
    blocks: &threads::Receiver<Raw>,
    heard: &mpsc::UnboundedSender<Heard>,
    transcribes: bool,
) {
    let mut resampler = Resampler::new(rate);
    let mut meter = Meter::new(rate);
    let mut chunk = Vec::with_capacity(CHUNK);
    let publish = |samples: Vec<f32>, chunk: &mut Vec<f32>| {
        for sample in samples {
            chunk.push(sample);
            if chunk.len() == CHUNK {
                let full = std::mem::replace(chunk, Vec::with_capacity(CHUNK));
                let _ = heard.send(Heard::Samples(full));
            }
        }
    };
    while let Ok(block) = blocks.recv() {
        match block {
            Raw::Samples(samples) => {
                for level in meter.push(&samples) {
                    if heard.send(Heard::Level(level)).is_err() {
                        return;
                    }
                }
                if transcribes {
                    publish(resampler.push(&samples), &mut chunk);
                }
            }
            Raw::Lost(loss) => {
                let _ = heard.send(Heard::Lost(loss));
                return;
            }
            Raw::Stop => {
                if transcribes {
                    publish(resampler.flush(), &mut chunk);
                }
                if !chunk.is_empty() {
                    let _ = heard.send(Heard::Samples(chunk));
                }
                let _ = heard.send(Heard::Ended);
                return;
            }
            Raw::Abort => return,
        }
    }
}

/// Low-pass before downsampling, keeping filter and phase across blocks. Slower rates, such as a
/// Bluetooth headset's 8 kHz call profile, are interpolated up.
struct Resampler {
    coefficients: Vec<f64>,
    history: Vec<f32>,
    position: usize,
    phase: f64,
    previous: f32,
    ratio: f64,
}

impl Resampler {
    fn new(rate: u32) -> Self {
        let ratio = f64::from(rate) / f64::from(RATE);
        let taps = if rate <= RATE { 1 } else { 63 };
        let middle = (taps - 1) as f64 / 2.;
        let cutoff = 7_200. / f64::from(rate);
        let mut coefficients: Vec<f64> = (0..taps)
            .map(|tap| {
                use std::f64::consts::PI;
                let x = tap as f64 - middle;
                let sinc = if x == 0. {
                    2. * cutoff
                } else {
                    (2. * PI * cutoff * x).sin() / (PI * x)
                };
                let window = if middle == 0. {
                    1.
                } else {
                    0.54 - 0.46 * (PI * tap as f64 / middle).cos()
                };
                sinc * window
            })
            .collect();
        let sum: f64 = coefficients.iter().sum();
        coefficients.iter_mut().for_each(|tap| *tap /= sum);
        Self {
            history: vec![0.; taps],
            coefficients,
            position: 0,
            // The first interpolated sample lands on the first one heard.
            phase: if ratio < 1. { 1. } else { 0. },
            previous: 0.,
            ratio,
        }
    }

    fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        // Devices go slightly past 1; the server rejects that.
        let clamp = |sample: f64| sample.clamp(-1., 1.) as f32;
        let mut out = Vec::with_capacity((samples.len() as f64 / self.ratio) as usize + 1);
        if self.ratio < 1. {
            for &sample in samples {
                let step = f64::from(sample - self.previous);
                while self.phase <= 1. {
                    out.push(clamp(f64::from(self.previous) + step * self.phase));
                    self.phase += self.ratio;
                }
                self.phase -= 1.;
                self.previous = sample;
            }
            return out;
        }
        let taps = self.history.len();
        for &sample in samples {
            self.history[self.position] = sample;
            self.phase += 1.;
            if self.phase >= self.ratio {
                self.phase -= self.ratio;
                let value = self.coefficients.iter().enumerate().map(|(tap, weight)| {
                    f64::from(self.history[(self.position + taps - tap) % taps]) * weight
                });
                out.push(clamp(value.sum()));
            }
            self.position = (self.position + 1) % taps;
        }
        out
    }

    fn flush(&mut self) -> Vec<f32> {
        match self.history.len() {
            1 => Vec::new(),
            taps => self.push(&vec![0.; taps - 1]),
        }
    }
}

struct Meter {
    rate: f32,
    heard: u32,
    energy: f32,
    level: f32,
}

impl Meter {
    fn new(rate: u32) -> Self {
        Self {
            rate: rate as f32,
            heard: 0,
            energy: 0.,
            level: 0.,
        }
    }

    fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        let mut levels = Vec::new();
        for sample in samples {
            self.energy += sample * sample;
            self.heard += 1;
            if self.heard as f32 >= self.rate / 20. {
                let target = ((self.energy / self.heard as f32).sqrt() * 4.).min(1.);
                // Softens brief peaks without delaying the meter.
                let time = if target > self.level { 0.075 } else { 0.2 };
                let decay = (-(self.heard as f32) / self.rate / time).exp();
                self.level = target + (self.level - target) * decay;
                levels.push(self.level);
                (self.heard, self.energy) = (0, 0.);
            }
        }
        levels
    }
}

/// Plays `T3_AUDIO_INPUT` (16 kHz mono 32-bit samples) at its speed, then silence. `missing` and
/// `blocked` stand for a machine without a microphone and one that refuses it.
fn file_source(raw: threads::Sender<Raw>) -> Result<u32, OpenError> {
    let input = std::env::var_os("T3_AUDIO_INPUT");
    let samples: Vec<f32> = match input.as_ref().and_then(|input| input.to_str()) {
        Some("missing") => return Err(OpenError::Missing),
        Some("blocked") => return Err(OpenError::Blocked),
        Some(path) => std::fs::read(path)
            .map_err(|_| OpenError::Failed)?
            .as_chunks()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect(),
        None => Vec::new(),
    };
    const BLOCK: usize = 320;
    let play = move || {
        let begun = Instant::now();
        for block in 0_u32.. {
            let from = block as usize * BLOCK;
            let mut sent = samples.get(from..).unwrap_or_default().to_vec();
            sent.resize(BLOCK, 0.);
            if raw.send(Raw::Samples(sent)).is_err() {
                return;
            }
            let due =
                Duration::from_secs_f64(f64::from(block + 1) * BLOCK as f64 / f64::from(RATE));
            std::thread::sleep(due.saturating_sub(begun.elapsed()));
        }
    };
    std::thread::Builder::new()
        .name("microphone-file".into())
        .spawn(play)
        .map_err(|_| OpenError::Failed)?;
    Ok(RATE)
}

/// Loopbacks of what the machine plays, which no browser lists either.
fn is_monitor(id: &str) -> bool {
    id.ends_with(".monitor")
}

fn device_id(device: &cpal::Device) -> Option<String> {
    let id = device.id().ok()?.to_string();
    (!is_monitor(&id)).then_some(id)
}

/// The microphones, as `{deviceId, label}`. Asks the system, so not on the main thread; `None`
/// when it does not answer.
pub fn list() -> Option<Vec<Value>> {
    if sound::is_null() {
        let named = std::env::var("T3_AUDIO_INPUTS").unwrap_or_default();
        let named = named.split(';').filter(|name| !name.is_empty());
        let listed = named.map(|name| json!({"deviceId": format!("test:{name}"), "label": name}));
        return Some(listed.collect());
    }
    let devices = cpal::default_host().input_devices().ok()?;
    let listed = devices.filter_map(|device| {
        let id = device_id(&device)?;
        let label = device.description().ok()?.name().to_owned();
        Some(json!({"deviceId": id, "label": label}))
    });
    Some(listed.collect())
}

fn open_error(error: &cpal::Error) -> OpenError {
    match error.kind() {
        ErrorKind::PermissionDenied => OpenError::Blocked,
        ErrorKind::DeviceNotAvailable | ErrorKind::HostUnavailable => OpenError::Missing,
        _ => OpenError::Failed,
    }
}

fn device_source(id: &str, raw: &threads::Sender<Raw>) -> Result<(u32, cpal::Stream), OpenError> {
    let host = cpal::default_host();
    let chosen = (!id.is_empty())
        .then(|| {
            host.input_devices()
                .ok()?
                .find(|d| device_id(d).as_deref() == Some(id))
        })
        .flatten();
    let device = chosen
        .or_else(|| host.default_input_device())
        .ok_or(OpenError::Missing)?;
    let config = device
        .default_input_config()
        .map_err(|error| open_error(&error))?;
    let raw = raw.clone();
    match config.sample_format() {
        SampleFormat::F32 => typed_source::<f32>(&device, &config, raw),
        SampleFormat::I16 => typed_source::<i16>(&device, &config, raw),
        SampleFormat::I24 => typed_source::<cpal::I24>(&device, &config, raw),
        SampleFormat::I32 => typed_source::<i32>(&device, &config, raw),
        SampleFormat::U16 => typed_source::<u16>(&device, &config, raw),
        SampleFormat::U8 => typed_source::<u8>(&device, &config, raw),
        _ => Err(OpenError::Failed),
    }
}

fn typed_source<T: SizedSample>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    raw: threads::Sender<Raw>,
) -> Result<(u32, cpal::Stream), OpenError>
where
    f32: FromSample<T>,
{
    let mut wanted = config.config();
    // PulseAudio otherwise hands over seconds of sound at once.
    if matches!(
        config.buffer_size(),
        cpal::SupportedBufferSize::Range { min, max } if (*min..=*max).contains(&(wanted.sample_rate / 25))
    ) {
        wanted.buffer_size = cpal::BufferSize::Fixed(wanted.sample_rate / 25);
    }
    let channels = usize::from(wanted.channels.max(1));
    let rate = wanted.sample_rate;
    let lost = raw.clone();
    let stream = device
        .build_input_stream(
            wanted,
            move |data: &[T], _| {
                let mono = data.chunks_exact(channels).map(|frame| {
                    let sum: f32 = frame.iter().map(|s| f32::from_sample(*s)).sum();
                    sum / channels as f32
                });
                let _ = raw.send(Raw::Samples(mono.collect()));
            },
            move |error: cpal::Error| {
                let loss = match error.kind() {
                    ErrorKind::DeviceNotAvailable => Loss::Disconnected,
                    ErrorKind::StreamInvalidated => Loss::Failed,
                    _ => return,
                };
                let _ = lost.send(Raw::Lost(loss));
            },
            Some(OPEN_TIME),
        )
        .map_err(|error| open_error(&error))?;
    stream.play().map_err(|error| open_error(&error))?;
    Ok((rate, stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tone keeps its loudness, length and place whatever the device's rate and block size are,
    /// and what a 16 kHz recording cannot hold is filtered out instead of folding back.
    #[test]
    fn every_rate_becomes_16_khz() {
        let tone = |rate: u32, pitch: f32| -> Vec<f32> {
            let step = pitch * std::f32::consts::TAU / rate as f32;
            (0..rate).map(|at| (at as f32 * step).sin() * 0.5).collect()
        };
        let loudness = |samples: &[f32]| {
            (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
        };
        for rate in [8_000, 16_000, 44_100, 48_000, 96_000] {
            let mut resampler = Resampler::new(rate);
            let mut out = Vec::new();
            for block in tone(rate, 440.).chunks(441) {
                out.extend(resampler.push(block));
            }
            let expected = RATE as usize;
            assert!(out.len().abs_diff(expected) <= 2, "{rate}: {}", out.len());
            assert!((loudness(&out[200..]) - 0.3535).abs() < 0.01, "{rate}");
        }
        let hiss = Resampler::new(48_000).push(&tone(48_000, 11_000.));
        assert!(loudness(&hiss[200..]) < 0.01);
    }
}
