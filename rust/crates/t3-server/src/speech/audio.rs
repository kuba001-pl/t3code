//! Silence filtering and chunking of a recording (`audio.ts`).

use std::ops::Range;

const RATE: usize = 16_000;
/// The samples Silero scores at a time.
pub(crate) const FRAME: usize = 512;

#[derive(Clone, Copy, Debug)]
pub(crate) struct AudioConfig {
    pub filter_silence: bool,
    pub native_streaming: bool,
    pub long_form: bool,
    pub max_audio_ms: i64,
}

struct Block {
    start: usize,
    pcm: Vec<f32>,
}

struct Pause {
    cut: usize,
    gap: f64,
}

/// A recording that is scored for speech as it arrives and handed on in pieces.
pub(crate) struct SpeechAudio {
    config: AudioConfig,
    prefill: usize,
    onset: usize,
    tail: usize,
    maximum: usize,
    minimum: usize,
    target: f64,
    blocks: Vec<Block>,
    probs: Vec<f64>,
    keep: Vec<bool>,
    length: usize,
    start: usize,
    stream_at: usize,
    in_speech: bool,
    onset_count: usize,
    hangover: usize,
}

const fn frames(milliseconds: usize) -> usize {
    (milliseconds * RATE).div_ceil(1000 * FRAME)
}

impl SpeechAudio {
    pub fn new(config: AudioConfig) -> Self {
        // Half of the model's limit leaves headroom for its output limit and offline retries.
        let maximum = usize::try_from(config.max_audio_ms)
            .ok()
            .filter(|limit| *limit > 0)
            .map_or(40 * RATE, |limit| (limit * RATE / 2000).max(1))
            .min(40 * RATE);
        Self {
            config,
            prefill: frames(450),
            onset: frames(60),
            tail: frames(if config.native_streaming { 1650 } else { 450 }),
            maximum,
            minimum: (5 * RATE).min(maximum / 4),
            target: ((30 * RATE) as f64).min(maximum as f64 * 0.75),
            blocks: Vec::new(),
            probs: Vec::new(),
            keep: Vec::new(),
            length: 0,
            start: 0,
            stream_at: 0,
            in_speech: false,
            onset_count: 0,
            hangover: 0,
        }
    }

    pub fn append(&mut self, pcm: Vec<f32>) {
        let start = self.length;
        self.length += pcm.len();
        self.blocks.push(Block { start, pcm });
    }

    pub fn samples(&self) -> usize {
        self.length
    }

    /// Everything received so far.
    pub fn audio(&self) -> Vec<f32> {
        self.raw(0..self.length)
    }

    fn raw(&self, range: Range<usize>) -> Vec<f32> {
        let mut output = Vec::with_capacity(range.len());
        let first = self
            .blocks
            .partition_point(|block| block.start + block.pcm.len() <= range.start);
        for block in &self.blocks[first..] {
            let left = range.start.max(block.start);
            let right = range.end.min(block.start + block.pcm.len());
            if left >= right {
                break;
            }
            output.extend_from_slice(&block.pcm[left - block.start..right - block.start]);
        }
        output
    }

    fn read(&self, range: Range<usize>) -> Vec<f32> {
        let mut pcm = self.raw(range.clone());
        if !self.config.filter_silence {
            return pcm;
        }
        let (mut count, mut at) = (0, range.start);
        while at < range.end {
            let end = range.end.min((at / FRAME + 1) * FRAME);
            if self.keep.get(at / FRAME).copied().unwrap_or(false) {
                pcm.copy_within(at - range.start..end - range.start, count);
                count += end - at;
            }
            at = end;
        }
        pcm.truncate(count);
        pcm
    }

    /// Takes the speech probabilities of the next frames; false when they are not the next ones.
    #[must_use]
    pub fn score(&mut self, first_frame: i64, scores: &[f64]) -> bool {
        if usize::try_from(first_frame) != Ok(self.probs.len())
            || !scores.iter().all(|p| (0.0..=1.0).contains(p))
        {
            return false;
        }
        for &probability in scores {
            let index = self.probs.len();
            self.probs.push(probability);
            let voiced = probability > 0.3;
            let mut kept = false;
            if !self.in_speech && voiced {
                self.onset_count += 1;
                if self.onset_count >= self.onset {
                    self.in_speech = true;
                    self.hangover = self.tail;
                    self.onset_count = 0;
                    self.keep[index.saturating_sub(self.prefill)..].fill(true);
                    kept = true;
                }
            } else if self.in_speech && voiced {
                self.hangover = self.tail;
                kept = true;
            } else if self.in_speech && self.hangover > 0 {
                self.hangover -= 1;
                kept = true;
            } else {
                self.in_speech = false;
                self.onset_count = 0;
            }
            self.keep.push(kept);
        }
        true
    }

    /// Silero's own timestamp thresholds, apart from the capture filter's 0.3.
    fn pauses(&self, samples: usize, is_final: bool) -> Vec<Pause> {
        let mut segments: Vec<Range<usize>> = Vec::new();
        let mut speech: Option<usize> = None;
        let mut silence: Option<usize> = None;
        for (index, &probability) in self.probs.iter().enumerate() {
            let at = index * FRAME;
            if probability >= 0.5 {
                silence = None;
                speech.get_or_insert(at);
            } else if let (true, Some(from)) = (probability < 0.35, speech) {
                let quiet = *silence.get_or_insert(at);
                if at - quiet >= RATE / 10 {
                    if quiet - from > RATE / 4 {
                        segments.push(from..quiet);
                    }
                    (speech, silence) = (None, None);
                }
            }
        }
        if let Some(from) = speech
            && samples.saturating_sub(from) > RATE / 4
        {
            segments.push(from..samples);
        }
        let mut pauses = Vec::new();
        let mut end = 0;
        let mut pause = |from: usize, to: usize| {
            if to > from {
                pauses.push(Pause {
                    cut: usize::midpoint(from, to),
                    gap: (to - from) as f64 / RATE as f64,
                });
            }
        };
        for segment in segments {
            pause(end, segment.start);
            end = segment.end;
        }
        // An open pause's midpoint can still move, so only final audio uses it.
        if is_final {
            pause(end, samples);
        }
        pauses
    }

    /// The pieces that are ready to be transcribed.
    pub fn take(&mut self, is_final: bool) -> Vec<Vec<f32>> {
        let samples = self.length.min(self.probs.len() * FRAME);
        // Preserve a very short utterance or syllable stopped before onset confirms.
        if is_final && self.onset_count > 0 {
            let from = (self.probs.len() - 1).saturating_sub(self.prefill);
            self.keep[from..].fill(true);
        }
        if self.config.native_streaming {
            return self.take_stream(samples);
        }
        let mut chunks = Vec::new();
        let lookahead = if is_final {
            0
        } else {
            self.minimum.max((self.prefill + self.onset) * FRAME)
        };
        let limit = self.maximum + lookahead;
        if !self.config.long_form && samples - self.start > limit {
            let pauses = self.pauses(samples, is_final);
            while samples - self.start > limit {
                let cut = self.cut(samples, &pauses);
                chunks.push(self.read(self.start..cut));
                self.start = cut;
            }
        }
        if is_final && samples > self.start {
            chunks.push(self.read(self.start..samples));
            self.start = samples;
        }
        chunks.retain(|chunk| !chunk.is_empty());
        chunks
    }

    fn take_stream(&mut self, samples: usize) -> Vec<Vec<f32>> {
        let output = self.read(self.stream_at..samples);
        let last_kept = (self.stream_at / FRAME..self.probs.len())
            .rev()
            .find(|frame| !self.config.filter_silence || self.keep[*frame])
            .map_or(self.stream_at, |frame| samples.min((frame + 1) * FRAME));
        self.stream_at = last_kept.max(samples.saturating_sub(self.prefill * FRAME));
        if output.is_empty() {
            Vec::new()
        } else {
            vec![output]
        }
    }

    /// Where the next chunk ends: the best pause near the target length, else a hard cut.
    fn cut(&self, samples: usize, pauses: &[Pause]) -> usize {
        let mut best: Option<(usize, f64)> = None;
        let mut fallback: Option<(usize, f64)> = None;
        for pause in pauses {
            let Some(position) = pause.cut.checked_sub(self.start) else {
                continue;
            };
            if position < self.minimum || position > self.maximum {
                continue;
            }
            let off_target = (position as f64 - self.target) / RATE as f64;
            let weight = if off_target > 0.0 { 0.1 } else { 0.05 };
            let score = pause.gap.min(1.0) - off_target.abs() * weight;
            let improves = |known: Option<(usize, f64)>| known.is_none_or(|(_, top)| score > top);
            if improves(fallback) {
                fallback = Some((pause.cut, score));
            }
            if samples - pause.cut >= self.minimum && improves(best) {
                best = Some((pause.cut, score));
            }
        }
        let left = samples - self.start;
        let hard = if left < self.maximum + self.minimum {
            left / 2
        } else {
            self.maximum
        };
        best.or(fallback).map_or(self.start + hard, |(cut, _)| cut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio(native_streaming: bool, filter_silence: bool) -> SpeechAudio {
        SpeechAudio::new(AudioConfig {
            filter_silence,
            native_streaming,
            long_form: false,
            max_audio_ms: 0,
        })
    }

    #[test]
    fn a_long_recording_is_cut_at_its_pauses_without_losing_a_sample() {
        let mut audio = audio(false, false);
        // 70 s of speech with half a second of silence after 28 s.
        let frames = 70 * RATE / FRAME;
        let pause = 28 * RATE / FRAME;
        let scores: Vec<f64> = (0..frames)
            .map(|frame| {
                if (pause..pause + 16).contains(&frame) {
                    0.0
                } else {
                    0.9
                }
            })
            .collect();
        let pcm: Vec<f32> = (0..frames * FRAME).map(|i| i as f32).collect();
        audio.append(pcm.clone());
        assert!(audio.score(0, &scores));
        let chunks = audio.take(true);
        assert_eq!(chunks[0].len(), (pause + 8) * FRAME);
        assert_eq!(chunks.concat(), pcm);
    }

    #[test]
    fn silence_is_left_out_but_the_start_of_speech_is_kept() {
        let mut audio = audio(true, true);
        audio.append(vec![0.5; 100 * FRAME]);
        let mut scores = vec![0.0; 100];
        scores[50..60].fill(0.9);
        assert!(audio.score(0, &scores));
        // 15 frames before the onset confirms, and the tail after the speech.
        let kept: usize = audio.take(true).iter().map(Vec::len).sum();
        assert_eq!(kept, (100 - (51 - 15)) * FRAME);
        assert!(!audio.score(3, &[0.1]));
    }
}
