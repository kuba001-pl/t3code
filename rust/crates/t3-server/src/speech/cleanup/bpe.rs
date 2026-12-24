//! The Hugging Face byte-level BPE of `tokenizer.json`. Each word is encoded alone, as the model
//! was trained: NFC, added tokens cut out, GPT-2 pieces, then ranked merges.

use std::collections::HashMap;
use std::sync::LazyLock;

use icu_normalizer::ComposingNormalizerBorrowed;
use regex::Regex;
use serde::Deserialize;

use crate::speech::js;

static PIECES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"'s|'t|'re|'ve|'m|'ll|'d| ?\p{L}+| ?\p{N}+| ?[^\s\p{L}\p{N}]+|\s+")
        .expect("a valid expression")
});

pub(crate) struct Window {
    /// The words from `start` to `end`.
    pub start: usize,
    pub end: usize,
    pub ids: Vec<i64>,
    /// Where in `ids` each word begins.
    pub first: Vec<usize>,
}

#[derive(Deserialize)]
struct Added {
    id: i64,
    content: String,
}

#[derive(Deserialize)]
struct Step {
    #[serde(rename = "type")]
    kind: Option<String>,
    add_prefix_space: Option<bool>,
    use_regex: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Merge {
    Joined(String),
    Pair(String, String),
}

#[derive(Deserialize)]
struct Model {
    #[serde(rename = "type")]
    kind: Option<String>,
    vocab: Option<HashMap<String, i64>>,
    merges: Option<Vec<Merge>>,
}

#[derive(Deserialize)]
struct TokenizerFile {
    #[serde(default)]
    added_tokens: Vec<Added>,
    normalizer: Option<Step>,
    pre_tokenizer: Option<Step>,
    model: Option<Model>,
}

pub(crate) struct Bpe {
    bytes: Vec<Option<i64>>,
    /// Rank and result of each mergeable pair.
    merges: HashMap<(i64, i64), (usize, i64)>,
    /// Longest first.
    added: Vec<Added>,
    cls: i64,
    sep: i64,
}

/// GPT-2's printable stand-in for each byte.
fn byte_chars() -> impl Iterator<Item = char> {
    let mut next = 255;
    (0..=255_u8).map(move |byte| {
        if matches!(byte, 0x21..=0x7e | 0xa1..=0xac | 0xae..) {
            char::from(byte)
        } else {
            next += 1;
            char::from_u32(next).expect("a character below U+0144")
        }
    })
}

impl Bpe {
    /// Fails on a tokenizer the model was not trained with.
    pub fn parse(json: &str) -> Result<Self, String> {
        let file: TokenizerFile = serde_json::from_str(json).map_err(|error| error.to_string())?;
        let Some(Model {
            kind: Some(kind),
            vocab: Some(vocab),
            merges: Some(merges),
        }) = file.model
        else {
            return Err("unsupported cleanup tokenizer model".into());
        };
        if kind != "BPE" {
            return Err("unsupported cleanup tokenizer model".into());
        }
        if file
            .normalizer
            .is_some_and(|step| step.kind.as_deref() != Some("NFC"))
        {
            return Err("unsupported cleanup tokenizer normalizer".into());
        }
        if !file.pre_tokenizer.is_some_and(|step| {
            step.kind.as_deref() == Some("ByteLevel")
                && step.add_prefix_space != Some(true)
                && step.use_regex != Some(false)
        }) {
            return Err("unsupported cleanup tokenizer pre-tokenizer".into());
        }
        let bytes: Vec<_> = byte_chars()
            .map(|c| vocab.get(c.encode_utf8(&mut [0; 4]) as &str).copied())
            .collect();
        if bytes[..0x80].contains(&None) {
            return Err("cleanup tokenizer is missing a byte".into());
        }
        let mut ranked = HashMap::with_capacity(merges.len());
        for (rank, merge) in merges.iter().enumerate() {
            let (left, right) = match merge {
                Merge::Joined(text) => match text.split_once(' ') {
                    Some(pair) => pair,
                    None => continue,
                },
                Merge::Pair(left, right) => (left.as_str(), right.as_str()),
            };
            if let (Some(&left_id), Some(&right_id), Some(&merged)) = (
                vocab.get(left),
                vocab.get(right),
                vocab.get(&format!("{left}{right}")),
            ) {
                ranked.entry((left_id, right_id)).or_insert((rank, merged));
            }
        }
        let special = |name: &str| {
            file.added_tokens
                .iter()
                .find(|token| token.content == name)
                .map(|token| token.id)
                .ok_or_else(|| format!("cleanup tokenizer has no {name}"))
        };
        let (cls, sep) = (special("[CLS]")?, special("[SEP]")?);
        let mut added = file.added_tokens;
        added.retain(|token| !js::trim(&token.content).is_empty());
        added.sort_by_key(|token| std::cmp::Reverse(token.content.len()));
        Ok(Self {
            bytes,
            merges: ranked,
            added,
            cls,
            sep,
        })
    }

    pub fn prefix_id(&self, token: &str) -> Option<i64> {
        self.added
            .iter()
            .find(|added| added.content == token)
            .map(|added| added.id)
    }

    fn piece(&self, text: &str, ids: &mut Vec<i64>) {
        let mut symbols: Vec<i64> = text
            .bytes()
            .filter_map(|byte| self.bytes[usize::from(byte)])
            .collect();
        while let Some((_, at, merged)) = symbols
            .windows(2)
            .enumerate()
            .filter_map(|(at, pair)| {
                let &(rank, merged) = self.merges.get(&(pair[0], pair[1]))?;
                Some((rank, at, merged))
            })
            .min()
        {
            symbols.splice(at..at + 2, [merged]);
        }
        ids.extend(symbols);
    }

    fn plain(&self, text: &str, ids: &mut Vec<i64>) {
        for piece in PIECES.find_iter(text) {
            self.piece(piece.as_str(), ids);
        }
    }

    pub fn word(&self, raw: &str) -> Vec<i64> {
        let mut ids = Vec::new();
        let normal = ComposingNormalizerBorrowed::new_nfc().normalize(raw);
        let mut rest: &str = &normal;
        while !rest.is_empty() {
            // The first added token in the text; of several there, the longest.
            let found = self
                .added
                .iter()
                .filter_map(|token| Some((rest.find(&token.content)?, token)))
                .min_by_key(|(at, token)| (*at, std::cmp::Reverse(token.content.len())));
            let Some((at, token)) = found else {
                self.plain(rest, &mut ids);
                break;
            };
            self.plain(&rest[..at], &mut ids);
            ids.push(token.id);
            rest = &rest[at + token.content.len()..];
        }
        ids
    }

    /// Windows of at most `max_tokens` that share up to `overlap` words with their neighbours.
    pub fn windows(
        &self,
        words: &[String],
        max_tokens: usize,
        prefix: &[i64],
        overlap: usize,
    ) -> Result<Vec<Window>, String> {
        let room = max_tokens.saturating_sub(2 + prefix.len()).max(1);
        let encoded = words
            .iter()
            .map(|word| {
                // The merges are quadratic in the length of a word.
                if js::length(word) > room * 8 {
                    return Err("cleanup atom exceeds input limit");
                }
                let ids = self.word(word);
                if ids.len() > room {
                    return Err("cleanup atom exceeds token window");
                }
                Ok(ids)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut windows = Vec::new();
        let mut start = 0;
        while start < words.len() {
            let mut ids = vec![self.cls];
            ids.extend(prefix);
            let mut first = Vec::new();
            let mut end = start;
            let mut used = 0;
            while end < words.len() && used + encoded[end].len() <= room {
                first.push(ids.len());
                ids.extend(&encoded[end]);
                used += encoded[end].len();
                end += 1;
            }
            ids.push(self.sep);
            windows.push(Window {
                start,
                end,
                ids,
                first,
            });
            if end == words.len() {
                break;
            }
            start = (end - overlap.min((end - start).saturating_sub(1))).max(start + 1);
        }
        Ok(windows)
    }
}
