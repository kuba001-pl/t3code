//! What a client asks for with a recording, and the bytes it sends
//! (`SpeechTranscriptionOptions`, `packages/shared/src/speech.ts`).

use serde_json::Value;

use super::words::CustomWord;
use crate::host::settings_schema;

/// Fits the largest valid options, with every spelling JSON-escaped.
pub(crate) const MAX_OPTIONS_BYTES: usize = 300_000;
const PCM16_FLAG: u32 = 0x8000_0000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Encoding {
    #[default]
    Float32,
    Pcm16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TranscriptionOptions {
    pub language: String,
    pub translate_to_english: bool,
    pub custom_words: Vec<CustomWord>,
    /// Recognition-only terms, such as the project name; never rewrite the transcript.
    pub hints: Vec<String>,
    pub remove_filler_words: bool,
    /// Kept for the separately consented clean-up of the transcript.
    pub correction_word: Option<String>,
    pub silence_filtering: bool,
}

/// A string whose length in UTF-16 units is in the range.
pub(crate) fn bounded(value: &Value, min: usize, max: usize) -> Option<String> {
    let text = value.as_str()?;
    (min..=max)
        .contains(&super::js::length(text))
        .then(|| text.to_owned())
}

/// `Schema.optionalKey`: left out or a value, never null.
pub(crate) fn optional<T>(
    value: Option<&Value>,
    decode: impl FnOnce(&Value) -> Option<T>,
) -> Option<Option<T>> {
    value.map_or(Some(None), |value| decode(value).map(Some))
}

pub(crate) fn custom_words(value: &Value) -> Option<Vec<CustomWord>> {
    let entries = value.as_array()?;
    let words = entries
        .iter()
        .map(|word| {
            let aliases = word.get("aliases")?.as_array()?;
            Some(CustomWord {
                term: bounded(word.get("term")?, 1, 50)?,
                aliases: aliases
                    .iter()
                    .map(|alias| bounded(alias, 1, 50))
                    .collect::<Option<Vec<_>>>()
                    .filter(|aliases| aliases.len() <= 8)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (words.len() <= 100 && settings_schema::unique_terms(entries)).then_some(words)
}

pub(crate) fn correction_word(value: &Value) -> Option<String> {
    bounded(value, 0, 50)
}

impl TranscriptionOptions {
    pub fn decode(value: &Value) -> Option<Self> {
        let options = value.as_object()?;
        Some(Self {
            language: bounded(options.get("speechLanguage")?, 2, 16)?,
            translate_to_english: options.get("speechTranslateToEnglish")?.as_bool()?,
            custom_words: custom_words(options.get("speechCustomWords")?)?,
            hints: optional(options.get("speechHints"), |hints| {
                hints
                    .as_array()?
                    .iter()
                    .map(|hint| bounded(hint, 1, 50))
                    .collect::<Option<Vec<_>>>()
                    .filter(|hints| hints.len() <= 8)
            })?
            .unwrap_or_default(),
            remove_filler_words: options.get("speechRemoveFillerWords")?.as_bool()?,
            correction_word: optional(options.get("speechCorrectionWord"), correction_word)?,
            silence_filtering: options
                .get("speechSilenceFiltering")
                .map_or(Some(true), Value::as_bool)?,
        })
    }
}

fn is_sample(sample: f32) -> bool {
    (-1.0..=1.0).contains(&sample)
}

/// The samples of an upload or a live chunk; none when they are not 16 kHz mono PCM.
pub(crate) fn decode_pcm(bytes: &[u8], encoding: Encoding) -> Option<Vec<f32>> {
    let samples: Vec<f32> = match encoding {
        Encoding::Pcm16 if bytes.len().is_multiple_of(2) => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
            .collect(),
        Encoding::Float32 if bytes.len().is_multiple_of(4) => {
            super::worker::bytes_to_samples(bytes)
        }
        _ => return None,
    };
    (!samples.is_empty() && samples.iter().all(|sample| is_sample(*sample))).then_some(samples)
}

/// An upload: a four-byte length whose top bit marks 16-bit samples, the options as JSON, then
/// the samples.
pub(crate) fn split_request(body: &[u8]) -> Option<(TranscriptionOptions, Encoding, &[u8])> {
    let header = u32::from_le_bytes(*body.first_chunk::<4>()?);
    let encoding = if header >= PCM16_FLAG {
        Encoding::Pcm16
    } else {
        Encoding::Float32
    };
    let length = (header & !PCM16_FLAG) as usize;
    if length > MAX_OPTIONS_BYTES || 4 + length >= body.len() {
        return None;
    }
    let (options, audio) = body[4..].split_at(length);
    // `TextDecoder` drops a byte order mark; the JSON parser would refuse it.
    let options = options.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(options);
    let options = TranscriptionOptions::decode(&serde_json::from_slice(options).ok()?)?;
    if encoding == Encoding::Pcm16 && !audio.len().is_multiple_of(2) {
        return None;
    }
    Some((options, encoding, audio))
}
