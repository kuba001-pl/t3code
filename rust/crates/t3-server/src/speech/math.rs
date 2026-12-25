//! Formulas as the words screen readers say for them (`MathSpeech.ts`). The programs that find
//! the words, KaTeX and Speech Rule Engine, are the ones T3 uses. They run in a script engine
//! in a worker, because they hold over a hundred megabytes that only this needs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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

#[derive(Debug, Deserialize)]
pub(crate) struct Formula {
    pub tex: String,
    pub display: bool,
}

#[derive(Default)]
struct Inner {
    /// One worker serves every request, so they take turns.
    worker: Mutex<Option<Worker>>,
    uses: AtomicU64,
}

#[derive(Clone, Default)]
pub(crate) struct MathSpeech(Arc<Inner>);

impl MathSpeech {
    /// Words for each formula in order; nothing for one that KaTeX cannot parse, which is read
    /// as its TeX.
    pub async fn speak(&self, formulas: &[Formula], language: &str) -> Vec<Option<String>> {
        if formulas.is_empty() {
            return Vec::new();
        }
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
            Ok(worker) => ask(&worker, formulas, language)
                .await
                .inspect(|_| *slot = Some(worker)),
            Err(error) => Err(error),
        };
        drop(slot);
        self.stop_when_idle();
        answer.unwrap_or_else(|error| {
            eprintln!("Formula speech failed; formulas are read as TeX. {error}");
            vec![None; formulas.len()]
        })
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
    language: &str,
) -> Result<Vec<Option<String>>, WorkerError> {
    let formulas: Vec<Value> = formulas
        .iter()
        .map(|formula| json!({ "tex": formula.tex, "display": formula.display }))
        .collect();
    let locale = language
        .split('-')
        .next()
        .unwrap_or_default()
        .to_lowercase();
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
