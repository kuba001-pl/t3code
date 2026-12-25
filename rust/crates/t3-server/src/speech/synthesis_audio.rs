//! The sound of spoken text: MP3 from PCM, clips, loudness, and text cut for a voice
//! (`synthesisAudio.ts`).

use rump3::{BitrateMode, DECODER_DELAY, ENCODER_DELAY, Encoder, EncoderOptions};

use std::sync::LazyLock;

use regex::Regex;
use t3_speech_native::audio::Audio;
use unicode_segmentation::UnicodeSegmentation as _;

use super::js;
use super::synthesis_timings::MP3_DELAY_SAMPLES;

pub(crate) const MAX_SYNTHESIS_BYTES: usize = 32 * 1024 * 1024;
const MP3_RATES: [u32; 9] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];

pub(crate) fn is_encodable(rate: u32, channels: usize) -> bool {
    MP3_RATES.contains(&rate) && (1..=2).contains(&channels)
}

/// Encodes mono samples as they arrive. The stream has no information frame, because its first
/// bytes are played before its last ones exist.
pub(crate) struct Mp3Encoder(Encoder);

impl Mp3Encoder {
    /// Nothing when MP3 has no such sample rate.
    pub fn new(rate: u32) -> Option<Self> {
        let options = EncoderOptions {
            bitrate: Some(BitrateMode::Cbr(if rate > 32000 { 64 } else { 48 })),
            info_frame: false,
            ..EncoderOptions::default()
        };
        let mut encoder = Encoder::new(rate, 1, options).ok()?;
        // Word timings count on the delay of LAME, which is a little longer.
        let silence = MP3_DELAY_SAMPLES - (ENCODER_DELAY + DECODER_DELAY) as usize;
        encoder.encode(&vec![0.0; silence], &mut Vec::new()).ok()?;
        Some(Self(encoder))
    }

    pub fn push(&mut self, pcm: &[i16]) -> Vec<u8> {
        let samples: Vec<f32> = pcm.iter().map(|s| f32::from(*s) / 32768.0).collect();
        let mut bytes = Vec::new();
        self.0
            .encode(&samples, &mut bytes)
            .expect("an encoder that has not finished");
        bytes
    }

    pub fn finish(mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        // LAME ends with at least this much silence, which can take one more frame.
        self.0
            .encode(&[0.0; 1152 - MP3_DELAY_SAMPLES], &mut bytes)
            .and_then(|()| self.0.finish(&mut bytes))
            .expect("an encoder that has not finished");
        bytes
    }
}

/// Mixes interleaved samples to mono 16-bit PCM.
pub(crate) fn mono(samples: &[f32], channels: usize) -> Vec<i16> {
    samples
        .chunks_exact(channels)
        .map(|frame| {
            let mean = frame.iter().copied().map(f64::from).sum::<f64>() / channels as f64;
            let sample = if mean.is_nan() {
                0.0
            } else {
                mean.clamp(-1.0, 1.0)
            };
            (sample * if sample < 0.0 { 32768.0 } else { 32767.0 }) as i16
        })
        .collect()
}

/// 16-bit PCM that arrives in pieces, which can split a sample or a frame.
pub(crate) struct PcmReader {
    channels: usize,
    pending: Vec<u8>,
}

impl PcmReader {
    pub fn new(channels: usize) -> Self {
        Self {
            channels,
            pending: Vec::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<i16> {
        self.pending.extend_from_slice(bytes);
        let whole = self.pending.len() - self.pending.len() % (2 * self.channels);
        let samples: Vec<f32> = self
            .pending
            .drain(..whole)
            .as_slice()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
            .collect();
        mono(&samples, self.channels)
    }
}

/// A sentence, and where it sits in its text in UTF-16 units.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct Line {
    pub text: String,
    pub start: usize,
    pub end: usize,
}

/// The sentences of each line. Each is spoken and timed on its own, so that its first audio
/// comes sooner and its words are timed once it is said, not its paragraph.
pub(crate) fn sentence_spans(text: &str) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        for sentence in line.trim_end_matches('\n').split_sentence_bounds() {
            let spoken = js::trim(sentence);
            if !spoken.is_empty() {
                let before = sentence.len() - sentence.trim_start_matches(js::is_space).len();
                let start = at + js::length(&sentence[..before]);
                lines.push(Line {
                    text: spoken.to_owned(),
                    start,
                    end: start + js::length(spoken),
                });
            }
            at += js::length(sentence);
        }
        at += usize::from(line.ends_with('\n'));
    }
    lines
}

/// Halves a text that a model refused as too long: at a sentence end, else a clause, a comma or
/// a space, before the middle. A text without any is halved between characters.
pub(crate) fn split_at_punctuation(text: &str) -> Option<[String; 2]> {
    static BREAKS: LazyLock<[Regex; 4]> = LazyLock::new(|| {
        let space = format!("[{}]", js::SPACE);
        [
            format!("[!.?…]{space}|[。！？]"),
            format!("[:;]{space}|[：；]"),
            format!("[,—]{space}|[，、]"),
            space,
        ]
        .map(|pattern| Regex::new(&pattern).expect("a valid expression"))
    });
    let middle = js::length(text) / 2;
    for marks in BREAKS.iter() {
        let breaks: Vec<usize> = marks.find_iter(text).map(|found| found.end()).collect();
        let before = breaks
            .iter()
            .rev()
            .find(|at| js::length(&text[..**at]) <= middle);
        if let Some(&at) = before.or(breaks.first())
            && at < text.len()
        {
            return Some([text[..at].to_owned(), text[at..].to_owned()]);
        }
    }
    let count = text.chars().count();
    if count < 2 {
        return None;
    }
    let (at, _) = text.char_indices().nth(count / 2)?;
    Some([text[..at].to_owned(), text[at..].to_owned()])
}

/// Text that Supertonic can speak, cleaned as its own implementation does (`py/helper.py`): its
/// index has no entry for emoji and some symbols, and refuses the whole text over one.
pub(crate) fn supertonic_text(text: &str) -> String {
    static EMOJI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"[\u{1F600}-\u{1F64F}\u{1F300}-\u{1F5FF}\u{1F680}-\u{1F6FF}\u{1F700}-\u{1F77F}\u{1F780}-\u{1F7FF}\u{1F800}-\u{1F8FF}\u{1F900}-\u{1F9FF}\u{1FA00}-\u{1FA6F}\u{1FA70}-\u{1FAFF}\u{2600}-\u{26FF}\u{2700}-\u{27BF}\u{1F1E6}-\u{1F1FF}\u{FE0F}\u{200D}]",
        )
        .expect("a valid expression")
    });
    static ABBREVIATIONS: LazyLock<[(Regex, &str); 2]> = LazyLock::new(|| {
        [
            (r"(?-u:\b)e\.g\.,", "for example,"),
            (r"(?-u:\b)i\.e\.,", "that is,"),
        ]
        .map(|(pattern, words)| (Regex::new(pattern).expect("a valid expression"), words))
    });
    static BEFORE_MARK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!("[{}]+([,.!?;:'])", js::SPACE)).expect("a valid expression")
    });
    static GAPS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[ \t]+").expect("a valid expression"));
    let plain = icu_normalizer::DecomposingNormalizerBorrowed::new_nfkd().normalize(text);
    let mut cleaned = String::with_capacity(plain.len());
    for c in EMOJI.replace_all(&plain, "").chars() {
        match c {
            '–' | '‑' | '—' => cleaned.push('-'),
            '“' | '”' => cleaned.push('"'),
            '‘' | '’' | '´' | '`' => cleaned.push('\''),
            '_' | '[' | ']' | '|' | '/' | '#' | '→' | '←' => cleaned.push(' '),
            '♥' | '☆' | '♡' | '©' | '\\' => {}
            '@' => cleaned.push_str(" at "),
            _ => cleaned.push(c),
        }
    }
    for (pattern, words) in ABBREVIATIONS.iter() {
        cleaned = pattern.replace_all(&cleaned, *words).into_owned();
    }
    cleaned
        .split('\n')
        .map(|line| {
            let line = BEFORE_MARK.replace_all(line, "$1");
            js::trim(&GAPS.replace_all(&line, " ")).to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The samples of a 16-bit WAV, such as a voice clip.
pub(crate) fn wav_audio(bytes: &[u8]) -> Result<Audio, String> {
    let number = |at: usize, size: usize| {
        let bytes = bytes.get(at..at + size)?;
        Some(
            bytes
                .iter()
                .rev()
                .fold(0_u32, |value, byte| value << 8 | u32::from(*byte)),
        )
    };
    let (mut channels, mut rate, mut bits) = (0, 0, 0);
    let mut at = 12;
    while let (Some(id), Some(size)) = (bytes.get(at..at + 4), number(at + 4, 4)) {
        let size = size as usize;
        if id == b"fmt " {
            channels = number(at + 10, 2).unwrap_or(0) as usize;
            rate = number(at + 12, 4).unwrap_or(0);
            bits = number(at + 22, 2).unwrap_or(0);
        } else if id == b"data" {
            if bits != 16 || channels == 0 {
                return Err("Voice clips must be 16-bit PCM WAV.".into());
            }
            let data = &bytes[at + 8..];
            let samples = data[..size.min(data.len())]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
                .collect();
            return Ok(Audio {
                samples,
                rate,
                channels,
            });
        }
        at += 8 + size + (size & 1);
    }
    Err("The voice clip has no audio.".into())
}

const CEILING: f64 = 0.89;

/// Turns peaks down smoothly instead of clipping them, which sounds like a pop: several local
/// models overshoot, most of all at the start of a call. It holds back the last few
/// milliseconds of each part to see the peaks ahead.
pub(crate) struct PeakLimiter {
    channels: usize,
    span: usize,
    release: f64,
    held: Vec<f32>,
    /// The targets of the last frames that left, so that a ramp goes on across parts.
    recent: Vec<f64>,
    gain: f64,
}

impl PeakLimiter {
    pub fn new(rate: u32, channels: usize) -> Self {
        let rate = f64::from(rate);
        let span = js::round(rate * 0.005).max(1.0) as usize;
        Self {
            channels,
            span,
            release: 1.0 - libm::exp(-1.0 / (rate * 0.15)),
            held: vec![0.0; span * channels],
            recent: vec![1.0; span],
            gain: 1.0,
        }
    }

    pub fn limit(&mut self, samples: &[f32]) -> Vec<f32> {
        self.run(samples, false)
    }

    /// What is held back, after the last part.
    pub fn flush(&mut self) -> Vec<f32> {
        self.run(&[], true)
    }

    fn run(&mut self, input: &[f32], is_last: bool) -> Vec<f32> {
        let (span, channels) = (self.span, self.channels);
        let mut samples = std::mem::take(&mut self.held);
        samples.extend_from_slice(input);
        let frames = samples.len() / channels;
        let ready = if is_last {
            frames
        } else {
            frames.saturating_sub(span)
        };
        let needed: Vec<f32> = samples
            .chunks_exact(channels)
            .map(|frame| {
                let peak = frame
                    .iter()
                    .map(|sample| f64::from(sample.abs()))
                    .fold(0.0, f64::max);
                if peak > CEILING {
                    (CEILING / peak) as f32
                } else {
                    1.0
                }
            })
            .collect();
        // The target of a frame is the lowest gain due within the next span; the mean of the
        // targets over the last span ramps down to the gain of a peak by the time it plays.
        let mut ahead = vec![0.0_f32; frames];
        let mut window = std::collections::VecDeque::new();
        for frame in (0..frames).rev() {
            while window
                .back()
                .is_some_and(|last: &usize| needed[*last] >= needed[frame])
            {
                window.pop_back();
            }
            window.push_back(frame);
            if window[0] >= frame + span {
                window.pop_front();
            }
            ahead[frame] = needed[window[0]];
        }
        let mut targets = std::mem::take(&mut self.recent);
        let mut sum: f64 = targets.iter().sum();
        targets.extend(ahead[..ready].iter().copied().map(f64::from));
        let mut out = Vec::with_capacity(ready * channels);
        for frame in 0..ready {
            sum += targets[span + frame] - targets[frame];
            let ramp = sum / span as f64;
            self.gain = if ramp < self.gain {
                ramp
            } else {
                self.gain + (ramp - self.gain) * self.release
            };
            for sample in &samples[frame * channels..(frame + 1) * channels] {
                out.push((f64::from(*sample) * self.gain) as f32);
            }
        }
        self.recent = targets.split_off(ready);
        self.held = samples.split_off(ready * channels);
        out
    }
}
