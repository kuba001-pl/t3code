//! The worker that runs audio.cpp (`localSynthesisWorker.ts`): one model that speaks, or one
//! that times words, for one request at a time.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use t3_speech_native::audio::{Aligner, Audio, AudioCpp, SpeechModel, SpeechRequest};

use super::synthesis_audio::{
    Line, Mp3Encoder, PeakLimiter, mono, split_at_punctuation, wav_audio,
};
use super::worker::{Message, bytes_to_samples};

/// About half a second at 44.1 kHz.
const ENCODE_SLICE: usize = 1152 * 20;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Load {
    pub library: PathBuf,
    pub backend: String,
    pub model: PathBuf,
    pub threads: usize,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Speak {
    pub lines: Vec<Line>,
    pub language: Option<String>,
    pub options: Vec<(String, String)>,
    /// A 16-bit WAV of the speaker that a voice-cloning model imitates.
    pub clip: Option<PathBuf>,
}

/// The samples are the bytes of the message, mono.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Align {
    pub rate: u32,
    pub text: String,
    pub language: String,
    pub options: Vec<(String, String)>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum Request {
    Load(Load),
    LoadAligner(Load),
    Speak(Speak),
    Align(Align),
}

impl Request {
    pub fn message(&self) -> Message {
        Message::new(serde_json::to_value(self).expect("a plain request"))
    }
}

/// The one message without an answer: stop after the piece in progress.
pub(crate) const CANCEL: &str = "cancel";

#[derive(Default)]
pub(crate) struct Synthesizer {
    model: Option<SpeechModel>,
    aligner: Option<Aligner>,
    clips: HashMap<PathBuf, Audio>,
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// The sound of one reply. One encoder and one limiter span it, so that it is a single stream.
struct Reply<'a> {
    send: &'a dyn Fn(&Message),
    cancelled: &'a AtomicBool,
    format: Option<(Mp3Encoder, PeakLimiter, u32, usize)>,
}

impl Reply<'_> {
    fn mp3(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let mut message = Message::new(json!({ "type": "mp3" }));
            message.data = bytes;
            (self.send)(&message);
        }
    }

    fn push(&mut self, audio: &Audio, line: &Line) -> Result<(), String> {
        if self.format.is_none() {
            let (rate, channels) = (audio.rate, audio.channels.max(1));
            let encoder = Mp3Encoder::new(rate)
                .ok_or_else(|| format!("MP3 has no sample rate of {rate}."))?;
            self.format = Some((encoder, PeakLimiter::new(rate, channels), rate, channels));
        }
        self.emit(line, |limiter| limiter.limit(&audio.samples));
        Ok(())
    }

    fn emit(&mut self, line: &Line, samples: impl FnOnce(&mut PeakLimiter) -> Vec<f32>) {
        let Some((mut encoder, mut limiter, rate, channels)) = self.format.take() else {
            return;
        };
        let pcm = mono(&samples(&mut limiter), channels);
        if !pcm.is_empty() {
            let mut message = Message::new(json!({
                "type": "pcm",
                "rate": rate,
                "start": line.start,
                "end": line.end,
            }));
            message.data = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
            (self.send)(&message);
        }
        // Encoding takes longer than speaking, so it leaves in slices.
        for slice in pcm.chunks(ENCODE_SLICE) {
            if self.cancelled.load(Ordering::Relaxed) {
                break;
            }
            self.mp3(encoder.push(slice));
        }
        self.format = Some((encoder, limiter, rate, channels));
    }

    fn finish(mut self, line: &Line) {
        self.emit(line, PeakLimiter::flush);
        if let Some((encoder, ..)) = self.format.take() {
            self.mp3(encoder.finish());
        }
    }
}

impl Synthesizer {
    pub fn answer(
        &mut self,
        request: &Message,
        cancelled: &AtomicBool,
        send: &dyn Fn(&Message),
    ) -> Result<Message, String> {
        let answer = match serde_json::from_value(request.header.clone()).map_err(message)? {
            Request::Load(load) => {
                let model = AudioCpp::load(&load.library)
                    .and_then(|library| {
                        library.speech_model(&load.model, &load.backend, load.threads)
                    })
                    .map_err(message)?;
                let answer = json!({ "backend": model.backend(), "languages": model.languages() });
                self.model = Some(model);
                answer
            }
            Request::LoadAligner(load) => {
                let aligner = AudioCpp::load(&load.library)
                    .and_then(|library| library.aligner(&load.model, &load.backend, load.threads))
                    .map_err(message)?;
                let answer = json!({ "backend": aligner.backend() });
                self.aligner = Some(aligner);
                answer
            }
            Request::Align(align) => {
                let audio = Audio {
                    samples: bytes_to_samples(&request.data),
                    rate: align.rate,
                    channels: 1,
                };
                let words = self
                    .aligner
                    .as_mut()
                    .ok_or("No alignment model is loaded.")?
                    .align(&audio, &align.text, &align.language, &align.options)
                    .map_err(message)?;
                let words: Vec<Value> = words
                    .iter()
                    .map(|word| json!([word.start_seconds, word.end_seconds]))
                    .collect();
                json!({ "words": words })
            }
            Request::Speak(speak) => {
                self.speak(speak, cancelled, send)?;
                json!({})
            }
        };
        Ok(Message::new(answer))
    }

    fn speak(
        &mut self,
        speak: Speak,
        cancelled: &AtomicBool,
        send: &dyn Fn(&Message),
    ) -> Result<(), String> {
        let is_cancelled = || cancelled.load(Ordering::Relaxed);
        if let Some(clip) = &speak.clip
            && !self.clips.contains_key(clip)
        {
            let audio = wav_audio(&std::fs::read(clip).map_err(message)?)?;
            self.clips.insert(clip.clone(), audio);
        }
        let voice = speak.clip.as_ref().and_then(|clip| self.clips.get(clip));
        let model = self.model.as_mut().ok_or("No speech model is loaded.")?;
        let mut reply = Reply {
            send,
            cancelled,
            format: None,
        };
        let mut pending: Vec<Line> = speak.lines.into_iter().rev().collect();
        let mut last = Line::default();
        while let Some(line) = pending.pop().filter(|_| !is_cancelled()) {
            last = line.clone();
            let mut spoke = false;
            let request = SpeechRequest {
                text: &line.text,
                language: speak.language.as_deref(),
                options: &speak.options,
                voice,
            };
            let outcome = (|| {
                let mut stream = model.speak(&request).map_err(message)?;
                while !is_cancelled()
                    && let Some(audio) = stream.next_audio().map_err(message)?
                {
                    spoke = true;
                    reply.push(&audio, &line)?;
                }
                Ok::<_, String>(())
            })();
            if let Err(error) = outcome {
                // A line already partly heard cannot be said again without repeating it.
                let parts = if spoke { None } else { retry(&error, &line) };
                pending.extend(parts.ok_or(error)?);
            }
        }
        if !is_cancelled() {
            reply.finish(&last);
        }
        Ok(())
    }
}

/// What to say instead of a line that the model refused, last part first.
fn retry(error: &str, line: &Line) -> Option<Vec<Line>> {
    static UNKNOWN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"no entry for codepoint ([0-9]+)").expect("a valid expression")
    });
    static TOO_LONG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"exceeds [0-9]+ symbols").expect("a valid expression"));
    let with = |text: String| Line {
        text,
        ..line.clone()
    };
    // Supertonic names a character outside its vocabulary.
    let unknown = UNKNOWN
        .captures(error)
        .and_then(|found| char::from_u32(found[1].parse().ok()?));
    if let Some(unknown) = unknown {
        let text = line.text.replace(unknown, " ");
        if text != line.text {
            let is_blank = super::js::trim(&text).is_empty();
            return Some(if is_blank {
                Vec::new()
            } else {
                vec![with(text)]
            });
        }
    }
    // Kokoro refuses a stretch over its phoneme limit without splitting it itself.
    if TOO_LONG.is_match(error) {
        let [first, second] = split_at_punctuation(&line.text)?;
        return Some(vec![with(second), with(first)]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_line_is_said_in_another_way() {
        let line = Line {
            text: "One 😀 two. Three, four".into(),
            start: 3,
            end: 26,
        };
        let texts = |error: &str| -> Option<Vec<String>> {
            Some(
                retry(error, &line)?
                    .into_iter()
                    .map(|line| line.text)
                    .collect(),
            )
        };
        assert_eq!(
            texts("no entry for codepoint 128512").unwrap(),
            ["One   two. Three, four"]
        );
        assert_eq!(texts("no entry for codepoint 120"), None);
        assert_eq!(
            texts("text exceeds 510 symbols").unwrap(),
            ["Three, four", "One 😀 two. "]
        );
        assert_eq!(texts("out of memory"), None);
    }
}
