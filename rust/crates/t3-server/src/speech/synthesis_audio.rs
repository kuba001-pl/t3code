//! The sound of spoken text: MP3 from PCM, clips, loudness, and text cut for a voice
//! (`synthesisAudio.ts`).

use rump3::{BitrateMode, DECODER_DELAY, ENCODER_DELAY, Encoder, EncoderOptions};

use super::synthesis_timings::MP3_DELAY_SAMPLES;

pub(crate) const MAX_SYNTHESIS_BYTES: usize = 32 * 1024 * 1024;
const MP3_RATES: [u32; 9] = [
    8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000,
];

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
        encoder
            .encode(&vec![0.0; silence], &mut Vec::new())
            .ok()?;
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
        self.0
            .finish(&mut bytes)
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
            .chunks_exact(2)
            .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0)
            .collect();
        mono(&samples, self.channels)
    }
}
