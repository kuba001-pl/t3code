//! Times the words of a reply in its audio, a stretch of text at a time as the audio arrives
//! (`SpeechAligner.ts`, `wordAlignment.ts`).

use icu_normalizer::DecomposingNormalizerBorrowed;
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use t3_speech_native::audio::Audio;

use super::cloud::SpokenPcm;
use super::js;
use super::local::LocalSpeech;
use super::synthesis_timings::{MP3_DELAY_SAMPLES, Word};

/// A star before every word lets the alignment pass over speech the text does not spell, such
/// as "twenty five" for "25". The text is given already romanized, as ASCII letters.
const OPTIONS: [(&str, &str); 2] = [
    ("text_normalization", "pre_romanized"),
    ("star_frequency", "segment"),
];

/// Letters that the aligner's alphabet writes as others; the rest only lose their marks.
fn latin_spelling(c: char) -> Option<&'static str> {
    Some(match c {
        'ß' => "ss",
        'æ' => "ae",
        'œ' => "oe",
        'ø' => "o",
        'đ' | 'ð' => "d",
        'þ' => "th",
        'ł' => "l",
        'ı' => "i",
        'ŋ' => "ng",
        'ħ' => "h",
        _ => return None,
    })
}

/// A word in lowercase ASCII letters and apostrophes, or nothing when it has letters outside the
/// Latin script. Digits and symbols drop out, which can leave it empty.
fn spelling(word: &str) -> Option<String> {
    let categories = CodePointMapData::<GeneralCategory>::new();
    let mut spelled = String::new();
    for c in DecomposingNormalizerBorrowed::new_nfkd()
        .normalize(&word.to_lowercase())
        .chars()
    {
        if c.is_ascii_lowercase() || c == '\'' {
            spelled.push(c);
        } else if let Some(letters) = latin_spelling(c) {
            spelled.push_str(letters);
        } else if GeneralCategoryGroup::Letter.contains(categories.get(c)) {
            return None;
        }
    }
    Some(spelled)
}

/// A word of the text: its place in UTF-16 units, and itself.
#[derive(Clone, Copy)]
struct TextWord<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

fn text_words(text: &str) -> Vec<TextWord<'_>> {
    let mut words = Vec::new();
    let mut at = 0;
    for part in text.split_inclusive(js::is_space) {
        let word = part.trim_end_matches(js::is_space);
        if !word.is_empty() {
            words.push(TextWord {
                start: at,
                end: at + js::length(word),
                text: word,
            });
        }
        at += js::length(part);
    }
    words
}

/// Spreads words over a time by their length, with longer pauses after punctuation.
fn estimate(words: &[TextWord], from: f64, to: f64, out: &mut Vec<Word>) {
    let weight = |word: &TextWord| {
        let pause = match word.text.chars().next_back() {
            Some('.' | '!' | '?' | '。' | '！' | '？') => 4,
            Some(',' | ';' | ':' | '，' | '、' | '；' | '：') => 2,
            _ => 0,
        };
        (js::length(word.text) + 1 + pause) as f64
    };
    let total = Some(words.iter().map(weight).sum::<f64>())
        .filter(|total| *total > 0.0)
        .unwrap_or(1.0);
    let span = (to - from).max(0.0);
    let mut elapsed = 0.0;
    for word in words {
        let start_seconds = from + elapsed / total * span;
        elapsed += weight(word);
        out.push(Word {
            start: word.start,
            end: word.end,
            start_seconds,
            end_seconds: from + elapsed / total * span,
        });
    }
}

/// Places the aligner's times, given for the spelled words in order, and spreads the rest
/// between their timed neighbors.
fn place(
    words: &[TextWord],
    spelled: &[bool],
    aligned: &[(f64, f64)],
    from: f64,
    to: f64,
) -> Vec<Word> {
    let mut out = Vec::with_capacity(words.len());
    let mut aligned = aligned.iter();
    let mut untimed = Vec::new();
    let mut previous_end = from;
    for (word, spelled) in words.iter().zip(spelled) {
        let timed = if *spelled { aligned.next() } else { None };
        let Some((start, end)) = timed else {
            untimed.push(*word);
            continue;
        };
        let start_seconds = from + start;
        estimate(&untimed, previous_end, start_seconds, &mut out);
        untimed.clear();
        let end_seconds = from + end;
        out.push(Word {
            start: word.start,
            end: word.end,
            start_seconds,
            end_seconds,
        });
        previous_end = end_seconds;
    }
    estimate(&untimed, previous_end, to, &mut out);
    out
}

pub(crate) struct AlignmentSession {
    local: LocalSpeech,
    text: String,
    language: String,
    /// The audio of the stretch of text that is still arriving.
    pending: Vec<SpokenPcm>,
}

impl AlignmentSession {
    /// Nothing until the word timing model is installed.
    pub fn open(local: &LocalSpeech, text: &str, language: &str) -> Option<Self> {
        if local.word_timing()?["state"] != "installed" {
            return None;
        }
        let code = language.to_lowercase();
        let code = code.split('-').next().unwrap_or_default();
        Some(Self {
            local: local.clone(),
            text: text.to_owned(),
            // Romanized text has no language of its own; the code is only recorded.
            language: if code == "auto" { "und" } else { code }.to_owned(),
            pending: Vec::new(),
        })
    }

    /// The words of the stretch before this one, once its audio is complete.
    pub async fn push(&mut self, audio: SpokenPcm) -> Vec<Word> {
        let is_next = self
            .pending
            .first()
            .is_some_and(|current| (current.start, current.end) != (audio.start, audio.end));
        let done = if is_next {
            std::mem::take(&mut self.pending)
        } else {
            Vec::new()
        };
        self.pending.push(audio);
        self.align(done).await
    }

    /// The words of the last stretch.
    pub async fn finish(&mut self) -> Vec<Word> {
        let done = std::mem::take(&mut self.pending);
        self.align(done).await
    }

    async fn align(&self, parts: Vec<SpokenPcm>) -> Vec<Word> {
        let Some(first) = parts.first() else {
            return Vec::new();
        };
        let rate = f64::from(first.rate);
        let samples: Vec<f32> = parts
            .iter()
            .flat_map(|part| part.pcm.iter().map(|sample| f32::from(*sample) / 32768.0))
            .collect();
        let from = first.start_seconds + MP3_DELAY_SAMPLES as f64 / rate;
        let to = from + samples.len() as f64 / rate;
        let words: Vec<TextWord> = text_words(&self.text)
            .into_iter()
            .filter(|word| word.start >= first.start && word.end <= first.end)
            .collect();
        let spellings: Vec<String> = words
            .iter()
            .map(|word| spelling(word.text).unwrap_or_default())
            .collect();
        let spelled: Vec<bool> = spellings.iter().map(|word| !word.is_empty()).collect();
        let transcript: Vec<&str> = spellings
            .iter()
            .map(String::as_str)
            .filter(|word| !word.is_empty())
            .collect();
        let count = transcript.len();
        let aligned = if count == 0 {
            Vec::new()
        } else {
            let audio = Audio {
                samples,
                rate: first.rate,
                channels: 1,
            };
            let options = OPTIONS.map(|(name, value)| (name.to_owned(), value.to_owned()));
            self.local
                .align(
                    audio,
                    transcript.join(" "),
                    self.language.clone(),
                    options.to_vec(),
                )
                .await
                .unwrap_or_else(|error| {
                    eprintln!("Word timing failed. {error}");
                    Vec::new()
                })
        };
        if aligned.len() == count {
            place(&words, &spelled, &aligned, from, to)
        } else {
            // Without a time for every spelled word, all are spread over the audio.
            place(&words, &vec![false; words.len()], &[], from, to)
        }
    }
}
