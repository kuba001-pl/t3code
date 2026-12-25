//! The tagger's `runtime.json`: weights beside the ONNX graph and decoding thresholds.

use std::collections::HashMap;

use serde::{Deserialize, Deserializer};

use super::crf::Crf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Asr {
    Qwen3,
    Parakeet,
}

impl Asr {
    pub fn name(self) -> &'static str {
        match self {
            Self::Qwen3 => "qwen3",
            Self::Parakeet => "parakeet",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Self::Qwen3, Self::Parakeet]
            .into_iter()
            .find(|asr| asr.name() == name)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Decode {
    pub keep_bias: f64,
    pub min_span: f64,
    pub min_punctuation: f64,
    pub min_punctuation_inside: f64,
    pub min_case: f64,
    pub delete_openers: bool,
    pub use_itn: bool,
}

#[derive(Debug)]
pub(crate) struct Config {
    pub max_tokens: usize,
    pub actions: Crf,
    /// Nine rows: the left 64, the right 64, and three flags of the pair.
    pub pair_weight: Vec<Vec<f32>>,
    pub pair_bias: Vec<f32>,
    pub prefix_tokens: bool,
    decode: Decode,
    by_asr: HashMap<String, Decode>,
}

/// The model's outputs with the width of each.
pub(crate) const OUTPUTS: [(&str, usize); 5] = [
    ("action_logits", 15),
    ("left_punct_proj", 64),
    ("right_punct_proj", 64),
    ("case_logits", 4),
    ("span_logits", 11),
];
pub(crate) const PAIR_WIDTH: usize = 131;

const ACTIONS: [&str; 15] = [
    "KEEP",
    "B_OPENER",
    "I_OPENER",
    "S_FILLER",
    "B_FILLER",
    "I_FILLER",
    "E_FILLER",
    "S_RESTART",
    "B_RESTART",
    "I_RESTART",
    "E_RESTART",
    "B_REPARANDUM",
    "I_REPARANDUM",
    "B_CUE",
    "I_CUE",
];
const PUNCTUATION_EDITS: [&str; 9] = [
    "KEEP_RAW",
    "STRIP_PUNCT",
    "SET_COMMA",
    "SET_PERIOD",
    "SET_QUESTION",
    "SET_EXCLAMATION",
    "SET_COLON",
    "SET_NEWLINE",
    "SET_BULLET",
];
const CASE_EDITS: [&str; 4] = ["KEEP_RAW", "CAP_FIRST", "LOWER_FIRST", "ALL_CAPS"];
const SPANS: [&str; 11] = [
    "O", "B_NUMBER", "I_NUMBER", "B_EMAIL", "I_EMAIL", "B_URL", "I_URL", "B_CODE", "I_CODE",
    "B_UNIT", "I_UNIT",
];

/// A key that may be missing but not `null`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DecodeFile {
    #[serde(deserialize_with = "present")]
    keep_bias: Option<f64>,
    #[serde(deserialize_with = "present")]
    min_span_prob: Option<f64>,
    #[serde(deserialize_with = "present")]
    min_punct_edit_prob: Option<f64>,
    #[serde(deserialize_with = "present")]
    min_nonseam_punct_edit_prob: Option<f64>,
    #[serde(deserialize_with = "present")]
    min_case_edit_prob: Option<f64>,
    #[serde(deserialize_with = "present")]
    delete_openers: Option<bool>,
    #[serde(deserialize_with = "present")]
    use_itn: Option<bool>,
}

#[derive(Deserialize)]
struct CrfFile {
    start: Vec<f64>,
    end: Vec<f64>,
    trans: Vec<Vec<f64>>,
}

#[derive(Deserialize)]
struct PairFile {
    weight: Vec<Vec<f64>>,
    bias: Vec<f64>,
}

#[derive(Deserialize)]
struct Heads {
    action: Vec<String>,
    punct_edit: Vec<String>,
    case_edit: Vec<String>,
    span: Vec<String>,
}

#[derive(Deserialize)]
struct SchemaFile {
    heads: Heads,
}

#[derive(Deserialize)]
struct RuntimeFile {
    schema_version: u32,
    max_seq_len: usize,
    #[serde(rename = "expected_folded_matmuls")]
    _matmuls: u64,
    action_crf: CrfFile,
    punct_pair: PairFile,
    #[serde(default, deserialize_with = "present")]
    decode: Option<DecodeFile>,
    #[serde(default, deserialize_with = "present")]
    decode_by_asr: Option<HashMap<String, DecodeFile>>,
    schema: SchemaFile,
    #[serde(default, deserialize_with = "present")]
    prefix_tokens: Option<bool>,
}

impl DecodeFile {
    fn read(self) -> Result<Decode, String> {
        let probability = |value: Option<f64>, default: f64| {
            let value = value.unwrap_or(default);
            (0.0..=1.0)
                .contains(&value)
                .then_some(value)
                .ok_or("cleanup runtime.json: a probability is out of range")
        };
        Ok(Decode {
            keep_bias: self.keep_bias.unwrap_or(0.2),
            min_span: probability(self.min_span_prob, 0.5)?,
            min_punctuation: probability(self.min_punct_edit_prob, 0.95)?,
            min_punctuation_inside: f64::from(
                probability(self.min_nonseam_punct_edit_prob, 0.85)? as f32
            ),
            min_case: probability(self.min_case_edit_prob, 0.95)?,
            delete_openers: self.delete_openers.unwrap_or(false),
            use_itn: self.use_itn.unwrap_or(true),
        })
    }
}

impl Config {
    /// Reads a file of schema 3; every dimension must be exact.
    pub fn parse(json: &str) -> Result<Self, String> {
        let file: RuntimeFile = serde_json::from_str(json).map_err(|error| error.to_string())?;
        let heads = &file.schema.heads;
        let (crf, pair) = (file.action_crf, file.punct_pair);
        let fits = file.schema_version == 3
            && (5..=512).contains(&file.max_seq_len)
            && heads.action == ACTIONS
            && heads.punct_edit == PUNCTUATION_EDITS
            && heads.case_edit == CASE_EDITS
            && heads.span == SPANS
            && [&crf.start, &crf.end]
                .into_iter()
                .chain(&crf.trans)
                .all(|row| row.len() == ACTIONS.len())
            && crf.trans.len() == ACTIONS.len()
            && pair.weight.len() == PUNCTUATION_EDITS.len()
            && pair.bias.len() == PUNCTUATION_EDITS.len()
            && pair.weight.iter().all(|row| row.len() == PAIR_WIDTH);
        if !fits {
            return Err("cleanup runtime.json does not match the contract".into());
        }
        let single = |values: Vec<f64>| {
            values
                .into_iter()
                .map(|value| {
                    let value = value as f32;
                    value
                        .is_finite()
                        .then_some(value)
                        .ok_or("cleanup runtime.json: invalid weight")
                })
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            max_tokens: file.max_seq_len,
            actions: Crf {
                start: crf.start,
                end: crf.end,
                trans: crf.trans,
            },
            pair_weight: pair
                .weight
                .into_iter()
                .map(single)
                .collect::<Result<_, _>>()?,
            pair_bias: single(pair.bias)?,
            prefix_tokens: file.prefix_tokens.unwrap_or(false),
            decode: file.decode.unwrap_or_default().read()?,
            by_asr: file
                .decode_by_asr
                .unwrap_or_default()
                .into_iter()
                .map(|(name, decode)| Ok((name, decode.read()?)))
                .collect::<Result<_, String>>()?,
        })
    }

    pub fn decode(&self, asr: Asr) -> &Decode {
        self.by_asr.get(asr.name()).unwrap_or(&self.decode)
    }
}
