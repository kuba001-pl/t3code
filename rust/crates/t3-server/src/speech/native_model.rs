//! A speech model loaded in its own process, as the server sees it (`native.ts`).

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use super::worker::{Message, Worker, WorkerError, WorkerOptions, samples_to_bytes};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GpuDevice {
    pub id: String,
    pub name: String,
}

pub(crate) async fn gpu_devices() -> Result<Vec<GpuDevice>, WorkerError> {
    let worker = Worker::start(WorkerOptions {
        mode: "model",
        env: Vec::new(),
    })?;
    let request = worker.request(Message::new(json!({ "kind": "discover" })));
    let reply = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .map_err(|_| WorkerError::new("Speech device discovery timed out."))??;
    let text = |device: &Value, key: &str| device[key].as_str().unwrap_or_default().to_owned();
    Ok(reply.header["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|device| GpuDevice {
            id: text(device, "id"),
            name: text(device, "name"),
        })
        .collect())
}

/// How a recording is transcribed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RecordingOptions {
    pub language: Option<String>,
    pub translate_to_english: bool,
    pub vocabulary: Vec<String>,
    pub filter_silence: bool,
    pub vad_path: Option<String>,
}

impl RecordingOptions {
    fn request(&self, kind: &str) -> Message {
        Message::new(json!({
            "kind": kind,
            "language": self.language,
            "translateTo": self.translate_to_english.then_some("en"),
            "vocabulary": self.vocabulary,
            "filterSilence": self.filter_silence,
            "vadPath": self.vad_path,
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartialText {
    pub committed: String,
    pub tentative: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Update {
    pub revision: u64,
    pub text: Option<PartialText>,
}

pub(crate) struct NativeModel {
    worker: Worker,
    pub backend: String,
    pub languages: Vec<String>,
    pub supports_streaming: bool,
    pub supports_long_form: bool,
    pub supports_translation: bool,
    pub supports_vocabulary: bool,
}

/// The library's default is a thread per core, and those spin while they wait on each other, so
/// a machine that is busy with agents slows a decode down several times over.
fn threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    cores.min((cores / 2).max(2))
}

impl NativeModel {
    /// Loads a model. "auto" retries on the CPU when GPU setup fails.
    pub async fn load(
        path: &Path,
        acceleration: &str,
        vad_path: Option<&Path>,
    ) -> Result<Self, WorkerError> {
        match Self::load_once(path, acceleration, vad_path).await {
            Err(_) if acceleration == "auto" => Self::load_once(path, "cpu", vad_path).await,
            result => result,
        }
    }

    async fn load_once(
        path: &Path,
        acceleration: &str,
        vad_path: Option<&Path>,
    ) -> Result<Self, WorkerError> {
        // Backend registration can initialize drivers even when model placement is CPU.
        let env: Vec<(&'static str, OsString)> = if acceleration == "cpu" {
            vec![("TRANSCRIBE_BACKENDS", "cpu".into())]
        } else {
            Vec::new()
        };
        let worker = Worker::start(WorkerOptions { mode: "model", env })?;
        let request = Message::new(json!({
            "kind": "load",
            "path": path.to_string_lossy(),
            "acceleration": acceleration,
            "vadPath": vad_path.map(|path| path.to_string_lossy()),
            "nThreads": threads(),
        }));
        let loaded = match worker.request(request).await {
            Ok(reply) => reply.header,
            Err(error) => {
                worker.dispose().await;
                return Err(error);
            }
        };
        let flag = |name: &str| loaded[name] == true;
        Ok(Self {
            backend: loaded["backend"].as_str().unwrap_or("unknown").to_owned(),
            languages: loaded["languages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|language| Some(language.as_str()?.to_owned()))
                .collect(),
            supports_streaming: flag("supportsStreaming"),
            supports_long_form: flag("supportsLongForm"),
            supports_translation: flag("supportsTranslation"),
            supports_vocabulary: flag("supportsVocabulary"),
            worker,
        })
    }

    pub fn is_on_cpu(&self) -> bool {
        self.backend.eq_ignore_ascii_case("cpu")
    }

    pub async fn begin(&self, options: &RecordingOptions) -> Result<(), WorkerError> {
        self.worker.request(options.request("begin")).await?;
        Ok(())
    }

    pub async fn feed(&self, pcm: &[f32]) -> Result<Update, WorkerError> {
        let mut request = Message::new(json!({ "kind": "feed" }));
        request.data = samples_to_bytes(pcm);
        let reply = self.worker.request(request).await?.header;
        let text = |key: &str| {
            reply["preview"][key]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        Ok(Update {
            revision: reply["revision"]
                .as_u64()
                .ok_or_else(|| WorkerError::new("Invalid speech stream response."))?,
            text: reply["preview"].is_object().then(|| PartialText {
                committed: text("committed"),
                tentative: text("tentative"),
            }),
        })
    }

    pub async fn finish(&self) -> Result<String, WorkerError> {
        let request = Message::new(json!({ "kind": "finish" }));
        self.text(request, "Invalid speech stream response.").await
    }

    async fn text(&self, request: Message, invalid: &str) -> Result<String, WorkerError> {
        let reply = self.worker.request(request).await?;
        let text = reply.header["text"].as_str();
        text.map(str::to_owned)
            .ok_or_else(|| WorkerError::new(invalid))
    }

    pub async fn reset(&self) -> Result<(), WorkerError> {
        if !self.worker.settled(Duration::from_secs(1)).await {
            return Err(WorkerError::new("Speech stream reset timed out."));
        }
        let request = Message::new(json!({ "kind": "reset" }));
        self.worker.request(request).await?;
        Ok(())
    }

    pub async fn transcribe(
        &self,
        pcm: &[f32],
        options: &RecordingOptions,
    ) -> Result<String, WorkerError> {
        let mut request = options.request("transcribe");
        request.data = samples_to_bytes(pcm);
        self.text(request, "Invalid speech process response.").await
    }

    /// Kills the process without waiting for it.
    pub fn stop(&self) {
        self.worker.stop();
    }

    /// Kills the process and waits until it is gone.
    pub async fn dispose(&self) {
        self.worker.dispose().await;
    }
}
