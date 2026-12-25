//! When each word of spoken text is heard, how loud the audio is, and how long an MP3 plays
//! (`synthesisTimings.ts`).

use serde_json::{Value, json};

use super::js;

/// What an MP3 encoder and decoder put before the sound; players keep it.
pub(crate) const MP3_DELAY_SAMPLES: usize = 1105;
const LEVEL_INTERVAL_SECONDS: f64 = 0.05;
const LEVEL_GAIN: f64 = 8.0;

/// A spoken word: UTF-16 offsets in the request's text and seconds into its audio.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Word {
    pub start: usize,
    pub end: usize,
    pub start_seconds: f64,
    pub end_seconds: f64,
}

impl Word {
    pub fn to_wire(self) -> Value {
        json!({
            "start": self.start,
            "end": self.end,
            "startSeconds": js::number(self.start_seconds),
            "endSeconds": js::number(self.end_seconds),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Level {
    pub seconds: f64,
    pub level: f64,
}

impl Level {
    pub fn to_wire(self) -> Value {
        json!({ "seconds": js::number(self.seconds), "level": js::number(self.level) })
    }
}

pub(crate) fn milliseconds(seconds: f64) -> f64 {
    js::round(seconds * 1000.0) / 1000.0
}

/// The loudness of mono audio that starts at `start` seconds, once for each step of the meter.
pub(crate) fn levels(pcm: &[i16], rate: u32, start: f64) -> Vec<Level> {
    let rate = f64::from(rate);
    let window = js::round(rate * LEVEL_INTERVAL_SECONDS).max(1.0) as usize;
    pcm.chunks(window)
        .enumerate()
        .map(|(index, part)| {
            let sum: f64 = part
                .iter()
                .map(|sample| (f64::from(*sample) / 32768.0).powi(2))
                .sum();
            let from = index * window;
            let middle = (from + from + part.len()) as f64 / 2.0 / rate;
            let level = ((sum / part.len() as f64).sqrt() * LEVEL_GAIN).min(1.0);
            Level {
                seconds: milliseconds(start + middle),
                level: js::round(level * 100.0) / 100.0,
            }
        })
        .collect()
}

const MPEG1_KBPS: [u32; 16] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
];
const MPEG2_KBPS: [u32; 16] = [
    0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
];
const MPEG1_RATES: [u32; 3] = [44100, 48000, 32000];

struct Frame {
    length: usize,
    seconds: f64,
}

/// The layer III frame whose header is at the start of `bytes`.
fn frame(bytes: &[u8]) -> Option<Frame> {
    let &[0xff, flags, info, ..] = bytes else {
        return None;
    };
    let version = (flags >> 3) & 3;
    if flags & 0xe0 != 0xe0 || version == 1 || (flags >> 1) & 3 != 1 {
        return None;
    }
    let kbps = usize::from(info >> 4);
    let base = *MPEG1_RATES.get(usize::from((info >> 2) & 3))?;
    let (kbps, rate, samples) = match version {
        3 => (MPEG1_KBPS[kbps], base, 1152),
        2 => (MPEG2_KBPS[kbps], base / 2, 576),
        _ => (MPEG2_KBPS[kbps], base / 4, 576),
    };
    if kbps == 0 {
        return None;
    }
    let bytes = samples / 8 * kbps * 1000 / rate + u32::from((info >> 1) & 1);
    Some(Frame {
        length: bytes as usize,
        seconds: f64::from(samples) / f64::from(rate),
    })
}

/// The length of the ID3v2 tag that `bytes` start with; it holds no audio.
fn tag_length(bytes: &[u8]) -> usize {
    match bytes {
        [b'I', b'D', b'3', _, _, _, a, b, c, d, ..] => [a, b, c, d]
            .iter()
            .fold(0, |size, byte| (size << 7) | usize::from(**byte))
            .saturating_add(10),
        _ => 0,
    }
}

/// A frame of an MP3 stream.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Position {
    pub offset: usize,
    pub seconds: f64,
}

/// The frame that plays at `seconds`; nothing until the bytes reach it.
pub(crate) fn frame_at(bytes: &[u8], seconds: f64) -> Option<Position> {
    let mut at = Position {
        offset: tag_length(bytes),
        seconds: 0.0,
    };
    while at.offset + 4 <= bytes.len() {
        let Some(frame) = frame(&bytes[at.offset..]) else {
            at.offset += 1;
            continue;
        };
        if at.offset + frame.length > bytes.len() {
            return None;
        }
        if at.seconds + frame.seconds > seconds {
            return Some(at);
        }
        at.seconds += frame.seconds;
        at.offset += frame.length;
    }
    None
}

/// Counts how long an MP3 stream plays as its bytes arrive.
#[derive(Debug, Default)]
pub(crate) struct Duration {
    carry: Vec<u8>,
    skip: usize,
    started: bool,
    pub seconds: f64,
}

impl Duration {
    pub fn push(&mut self, chunk: &[u8]) {
        self.carry.extend_from_slice(chunk);
        if !self.started {
            if self.carry.len() < 10 {
                return;
            }
            self.started = true;
            self.skip = tag_length(&self.carry);
        }
        let skipped = self.skip.min(self.carry.len());
        self.skip -= skipped;
        let mut at = skipped;
        while at + 4 <= self.carry.len() {
            let Some(frame) = frame(&self.carry[at..]) else {
                at += 1;
                continue;
            };
            if at + frame.length > self.carry.len() {
                break;
            }
            self.seconds += frame.seconds;
            at += frame.length;
        }
        self.carry.drain(..at);
    }
}

/// What a provider says of the characters its audio speaks.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct CharacterAlignment {
    characters: Vec<String>,
    character_start_times_seconds: Vec<f64>,
    character_end_times_seconds: Vec<f64>,
}

/// Turns the alignment of single characters into words. Once the characters differ from the
/// text there are no more words, because a wrong highlight is worse than none.
pub(crate) struct AlignedWords<'a> {
    rest: &'a str,
    offset: usize,
    matching: bool,
    open: Option<Word>,
    voiced: bool,
}

impl<'a> AlignedWords<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            rest: text,
            offset: 0,
            matching: true,
            open: None,
            voiced: false,
        }
    }

    /// Ends the open word. Emoji take no time because they are not spoken.
    fn close(&mut self, words: &mut Vec<Word>) {
        let voiced = std::mem::take(&mut self.voiced);
        words.extend(self.open.take().filter(|_| voiced));
    }

    pub fn push(&mut self, alignment: &CharacterAlignment) -> Vec<Word> {
        let mut words = Vec::new();
        for (index, character) in alignment.characters.iter().enumerate() {
            let times = alignment
                .character_start_times_seconds
                .get(index)
                .zip(alignment.character_end_times_seconds.get(index));
            let rest = self.rest.strip_prefix(character.as_str());
            let (Some((&start, &end)), Some(rest)) = (times, rest) else {
                self.matching = false;
                self.open = None;
                break;
            };
            if !self.matching {
                break;
            }
            let next = self.offset + js::length(character);
            if !character.is_empty() && character.chars().all(js::is_space) {
                self.close(&mut words);
            } else {
                let open = self.open.get_or_insert(Word {
                    start: self.offset,
                    end: next,
                    start_seconds: milliseconds(start),
                    end_seconds: 0.0,
                });
                open.end = next;
                open.end_seconds = milliseconds(end);
                self.voiced |= end > start;
            }
            self.offset = next;
            self.rest = rest;
        }
        words
    }

    pub fn end(&mut self) -> Vec<Word> {
        let mut words = Vec::new();
        if self.matching && self.rest.is_empty() {
            self.close(&mut words);
        }
        words
    }
}
