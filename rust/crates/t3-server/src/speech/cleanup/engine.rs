//! The worker side of [`super::Tagger`]: the ONNX model and everything around its scores.

use std::path::Path;
use std::time::{Duration, Instant};

use ort::logging::LogLevel;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use serde_json::{Value, json};

use super::atoms::atomize;
use super::bpe::{Bpe, Window};
use super::config::{Asr, Config, OUTPUTS};
use super::decode::{Scores, decode_line};
use super::safety::ProtectedTerms;
use super::{MODEL, RUNTIME, TOKENIZER};
use crate::speech::worker::Message;

/// What the model takes outside Core ML.
const MAX_TOKENS: usize = 256;
const OVERLAP_ATOMS: usize = 16;
const STARTUP: Duration = Duration::from_secs(30);

type Result<T> = std::result::Result<T, String>;

/// How long a loaded model may take: 350 ms and 250 ms for each further window, at most a second.
fn warm_budget(windows: usize) -> Duration {
    Duration::from_millis((350 + 250 * windows.saturating_sub(1) as u64).min(1000))
}

#[derive(Default)]
pub(crate) struct Engine(Option<Loaded>);

struct Loaded {
    config: Config,
    bpe: Bpe,
    session: Session,
}

impl Engine {
    pub fn answer(&mut self, request: &Value) -> Result<Message> {
        let text = |name: &str| {
            request[name]
                .as_str()
                .ok_or_else(|| format!("missing {name}"))
        };
        match text("kind")? {
            "load" => {
                self.0 = Some(Loaded::open(
                    Path::new(text("folder")?),
                    Path::new(text("library")?),
                )?);
                Ok(Message::default())
            }
            "clean" => {
                let loaded = self.0.as_mut().ok_or("no cleanup model")?;
                let terms: Vec<_> = request["terms"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let asr = Asr::parse(text("asr")?).ok_or("unknown speech model")?;
                let budget = request["budgetMs"].as_u64().map(Duration::from_millis);
                let cleaned = loaded.clean(text("text")?, asr, &terms, budget)?;
                Ok(Message::new(json!({ "text": cleaned })))
            }
            kind => Err(format!("unknown request {kind}")),
        }
    }
}

impl Loaded {
    fn open(folder: &Path, library: &Path) -> Result<Self> {
        let read = |name: &str| {
            std::fs::read_to_string(folder.join(name)).map_err(|error| error.to_string())
        };
        let config = Config::parse(&read(RUNTIME)?)?;
        let bpe = Bpe::parse(&read(TOKENIZER)?)?;
        let session = open_session(&folder.join(MODEL), library)?;
        let has = |outlets: &[ort::value::Outlet], name: &str| {
            outlets.iter().any(|outlet| outlet.name() == name)
        };
        if !["input_ids", "attention_mask"]
            .iter()
            .all(|name| has(session.inputs(), name))
            || !OUTPUTS.iter().all(|(name, _)| has(session.outputs(), name))
        {
            return Err("cleanup model inputs or outputs do not match the contract".into());
        }
        let mut loaded = Self {
            config,
            bpe,
            session,
        };
        for asr in [Asr::Qwen3, Asr::Parakeet] {
            loaded.prefix(asr)?;
        }
        // The first run is slow and must not cost the first dictation its deadline.
        let windows = loaded.windows("Warm up the cleanup model.", Asr::Qwen3)?;
        loaded.score(&windows, Instant::now() + STARTUP)?;
        Ok(loaded)
    }

    fn prefix(&self, asr: Asr) -> Result<Vec<i64>> {
        if !self.config.prefix_tokens {
            return Ok(Vec::new());
        }
        [&format!("<asr:{}>", asr.name()), "<style:prose>"]
            .into_iter()
            .map(|token| {
                self.bpe
                    .prefix_id(token)
                    .ok_or_else(|| format!("cleanup tokenizer lacks {token}"))
            })
            .collect()
    }

    fn windows(&self, line: &str, asr: Asr) -> Result<Vec<Window>> {
        self.bpe.windows(
            &atomize(line).words(),
            self.config.max_tokens.min(MAX_TOKENS),
            &self.prefix(asr)?,
            OVERLAP_ATOMS,
        )
    }

    /// The scores of every word; where windows overlap, those furthest from an edge.
    fn score(&mut self, windows: &[Window], until: Instant) -> Result<Vec<Scores>> {
        let length = windows.last().map_or(0, |window| window.end);
        let mut scores = vec![Scores::default(); length];
        let mut margins = vec![0; length];
        for window in windows {
            if Instant::now() >= until {
                return Err("cleanup deadline expired".into());
            }
            let heads = self.run(&window.ids)?;
            for (local, at) in window.first.iter().enumerate() {
                let margin = local.min(window.first.len() - 1 - local) + 1;
                let word = window.start + local;
                if margin <= margins[word] {
                    continue;
                }
                margins[word] = margin;
                let row = |head: usize| {
                    let width = OUTPUTS[head].1;
                    heads[head][at * width..(at + 1) * width].to_vec()
                };
                scores[word] = Scores {
                    action: row(0),
                    left: row(1),
                    right: row(2),
                    case: row(3),
                    span: row(4),
                };
            }
        }
        if margins.contains(&0) {
            return Err("cleanup atom without scores".into());
        }
        Ok(scores)
    }

    fn run(&mut self, ids: &[i64]) -> Result<Vec<Vec<f32>>> {
        let length = ids.len();
        let tensor = |values: Vec<i64>| Tensor::from_array(([1, length], values)).map_err(text);
        let outputs = self
            .session
            .run(ort::inputs![
                "input_ids" => tensor(ids.to_vec())?,
                "attention_mask" => tensor(vec![1; length])?,
            ])
            .map_err(text)?;
        OUTPUTS
            .iter()
            .map(|&(name, width)| {
                let (shape, values) = outputs
                    .get(name)
                    .ok_or_else(|| format!("missing output {name}"))?
                    .try_extract_tensor::<f32>()
                    .map_err(text)?;
                let fits = shape.iter().copied().eq([1, length as i64, width as i64])
                    && values.iter().all(|value| value.is_finite());
                fits.then(|| values.to_vec())
                    .ok_or_else(|| "cleanup head dimensions or values are invalid".to_owned())
            })
            .collect()
    }

    /// The cleaned text, or nothing when the time runs out.
    fn clean(
        &mut self,
        text: &str,
        asr: Asr,
        terms: &[&str],
        budget: Option<Duration>,
    ) -> Result<Option<String>> {
        let started = Instant::now();
        let lines = text
            .split('\n')
            .map(|line| Ok((line, self.windows(line, asr)?)))
            .collect::<Result<Vec<_>>>()?;
        let count = lines.iter().map(|(_, windows)| windows.len()).sum();
        let until = started + budget.unwrap_or_else(|| warm_budget(count));
        let terms = ProtectedTerms::new(terms);
        let mut cleaned = Vec::with_capacity(lines.len());
        for (line, windows) in lines {
            if windows.is_empty() {
                cleaned.push(line.to_owned());
                continue;
            }
            let scores = self.score(&windows, until)?;
            cleaned.push(decode_line(
                &atomize(line),
                &scores,
                &self.config,
                asr,
                &terms,
            ));
        }
        Ok((Instant::now() < until).then(|| cleaned.join("\n")))
    }
}

#[expect(clippy::needless_pass_by_value, reason = "for map_err")]
fn text(error: impl ToString) -> String {
    error.to_string()
}

fn open_session(model: &Path, library: &Path) -> Result<Session> {
    let environment = ort::init_from(library)
        .map_err(text)?
        .with_telemetry(false)
        .build()
        .map_err(text)?;
    environment.set_log_level(LogLevel::Error);
    Session::builder(&environment)
        .map_err(text)?
        .with_log_level(LogLevel::Error)
        .map_err(text)?
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(text)?
        .with_intra_threads(1)
        .map_err(text)?
        .with_inter_threads(1)
        .map_err(text)?
        .commit_from_file(model)
        .map_err(text)
}
