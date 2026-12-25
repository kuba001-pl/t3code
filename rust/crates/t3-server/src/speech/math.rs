//! Formulas as the words screen readers say for them (`MathSpeech.ts`). The programs that find
//! the words, KaTeX and Speech Rule Engine, are the ones T3 uses. They run in a script engine
//! in a worker, because they hold over a hundred megabytes that only this needs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use rquickjs::{CatchResultExt as _, Context, Function, Promise, Runtime};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::worker::{Message, Worker, WorkerError, WorkerOptions};

const SETUP: &str = include_str!("../../assets/math/setup.js");
const PROGRAMS: &[u8] = include_bytes!("../../assets/math/engine.json.zst");
/// Reading further text of the same message comes well within this.
const IDLE: Duration = Duration::from_secs(300);

/// Formulas whose words are kept: a message is read again, and one often repeats its symbols.
const KEPT: usize = 2000;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash)]
pub(crate) struct Formula {
    pub tex: String,
    pub display: bool,
}

/// Words by language and formula.
type Known = HashMap<String, HashMap<Formula, Option<String>>>;

#[derive(Default)]
struct Inner {
    /// One worker serves every request, so they take turns.
    worker: Mutex<Option<Worker>>,
    uses: AtomicU64,
    known: std::sync::Mutex<Known>,
}

#[derive(Clone, Default)]
pub(crate) struct MathSpeech(Arc<Inner>);

impl MathSpeech {
    /// Words for each formula in order; nothing for one that KaTeX cannot parse, which is read
    /// as its TeX.
    pub async fn speak(&self, formulas: &[Formula], language: &str) -> Vec<Option<String>> {
        let locale = language
            .split('-')
            .next()
            .unwrap_or_default()
            .to_lowercase();
        let mut words: HashMap<&Formula, Option<String>> = HashMap::new();
        let mut unknown = Vec::new();
        for formula in formulas {
            if words.contains_key(formula) {
                continue;
            }
            let known = self
                .known()
                .get(&locale)
                .and_then(|known| known.get(formula))
                .cloned();
            if known.is_none() {
                unknown.push(formula.clone());
            }
            words.insert(formula, known.flatten());
        }
        if !unknown.is_empty()
            && let Some(read) = self.read(&unknown, &locale).await
        {
            for (formula, read) in unknown.iter().zip(&read) {
                if let Some(word) = words.get_mut(formula) {
                    word.clone_from(read);
                }
            }
            let mut known = self.known();
            if known.values().map(HashMap::len).sum::<usize>() > KEPT {
                known.clear();
            }
            known
                .entry(locale)
                .or_default()
                .extend(unknown.into_iter().zip(read));
        }
        formulas
            .iter()
            .map(|formula| words[formula].clone())
            .collect()
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.0.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn read(&self, formulas: &[Formula], locale: &str) -> Option<Vec<Option<String>>> {
        let mut slot = self.0.worker.lock().await;
        // Out of its slot, so that a request that is given up takes its worker along.
        let answer = match slot.take().filter(Worker::is_alive) {
            Some(worker) => Ok(worker),
            None => Worker::start(WorkerOptions {
                mode: "math",
                env: Vec::new(),
            }),
        };
        let answer = match answer {
            Ok(worker) => ask(&worker, formulas, locale)
                .await
                .inspect(|_| *slot = Some(worker)),
            Err(error) => Err(error),
        };
        drop(slot);
        self.stop_when_idle();
        answer
            .inspect_err(|error| {
                eprintln!("Formula speech failed; formulas are read as TeX. {error}");
            })
            .ok()
    }

    fn stop_when_idle(&self) {
        let inner = self.0.clone();
        let uses = inner.uses.fetch_add(1, Ordering::Relaxed) + 1;
        tokio::spawn(async move {
            tokio::time::sleep(IDLE).await;
            if inner.uses.load(Ordering::Relaxed) == uses
                && let Ok(mut slot) = inner.worker.try_lock()
            {
                *slot = None;
            }
        });
    }

    pub async fn close(&self) {
        // A request that is still running ends with the connection, and its worker with it.
        let worker = self
            .0
            .worker
            .try_lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(worker) = worker {
            worker.dispose().await;
        }
    }
}

async fn ask(
    worker: &Worker,
    formulas: &[Formula],
    locale: &str,
) -> Result<Vec<Option<String>>, WorkerError> {
    let formulas: Vec<Value> = formulas
        .iter()
        .map(|formula| json!({ "tex": formula.tex, "display": formula.display }))
        .collect();
    let request = json!({ "language": locale, "formulas": formulas });
    let mut answer = worker.request(Message::new(request)).await?;
    serde_json::from_value(answer.header["words"].take())
        .map_err(|error| WorkerError::new(error.to_string()))
}

/// The worker's side: the script engine, with the programs loaded.
pub(crate) struct Reader(Context);

impl Reader {
    /// What a deeply nested formula may take. The thread that reads needs somewhat more.
    pub const STACK: usize = 64 * 1024 * 1024;

    pub fn start() -> Result<Self, String> {
        let text = zstd::decode_all(PROGRAMS).map_err(|error| error.to_string())?;
        let programs: HashMap<String, String> =
            serde_json::from_slice(&text).map_err(|error| error.to_string())?;
        let runtime = Runtime::new().map_err(|error| error.to_string())?;
        runtime.set_max_stack_size(Self::STACK);
        let context = Context::full(&runtime).map_err(|error| error.to_string())?;
        context.with(|js| {
            let load = Function::new(js.clone(), move |name: String| {
                let program = programs.get(&name).cloned();
                program.ok_or_else(|| rquickjs::Error::from(std::io::Error::other(name)))
            });
            load.and_then(|load| js.globals().set("load", load))
                .and_then(|()| js.eval::<(), _>(SETUP))
                .catch(&js)
                .map_err(|error| error.to_string())
        })?;
        Ok(Self(context))
    }

    pub fn answer(&self, request: &Value) -> Result<Message, String> {
        let words = self.0.with(|js| {
            js.globals()
                .get::<_, Function>("speakAll")
                .and_then(|speak| speak.call::<_, Promise>((request.to_string(),)))
                .and_then(|words| words.finish::<String>())
                .catch(&js)
                .map_err(|error| error.to_string())
        })?;
        let words: Value = serde_json::from_str(&words).map_err(|error| error.to_string())?;
        Ok(Message::new(json!({ "words": words })))
    }
}
