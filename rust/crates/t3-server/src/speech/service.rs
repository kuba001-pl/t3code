//! Transcription with a model on this environment: which model, its worker process, recordings
//! and live streams (`SpeechService.ts`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

use super::catalog::{self, SpeechModel};
use super::cleanup::{self, Tagger};
use super::native_model::{GpuDevice, NativeModel, PartialText, RecordingOptions, Update};
use super::options::{Encoding, TranscriptionOptions, decode_pcm};
use super::store::{ModelStore, OnProgress, Progress};
use super::words::{self, Corrector};
use super::{js, libraries};
use crate::host::settings::SettingsStore;

const PREPARED_MODEL_IDLE: Duration = Duration::from_secs(5 * 60);
const SILENCE_RETRY: Duration = Duration::from_secs(10 * 60);
/// One second of 32-bit samples.
pub(crate) const MAX_CHUNK_BYTES: usize = 16_000 * 4;

#[derive(Clone, Debug)]
pub(crate) enum SpeechError {
    InvalidAudio(&'static str),
    Unsupported,
    Busy(&'static str),
    ModelNotFound(String),
    DownloadCancelled(String),
    Operation {
        operation: &'static str,
        cause: String,
    },
}

impl SpeechError {
    fn operation(operation: &'static str, cause: impl std::fmt::Display) -> Self {
        Self::Operation {
            operation,
            cause: cause.to_string(),
        }
    }
}

impl std::fmt::Display for SpeechError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidAudio(message) => f.write_str(message),
            Self::Unsupported => f.write_str("This platform has no speech library."),
            Self::Busy(operation) => write!(f, "Speech is busy: {operation}."),
            Self::ModelNotFound(id) => write!(f, "Speech model {id} was not found."),
            Self::DownloadCancelled(id) => write!(f, "The download of {id} was cancelled."),
            Self::Operation { operation, cause } => {
                write!(f, "Environment speech {operation} failed. {cause}")
            }
        }
    }
}

type Result<T> = std::result::Result<T, SpeechError>;

/// Ends when the model is unloaded or the server stops.
#[derive(Clone)]
struct Lifetime(watch::Receiver<bool>);

impl Lifetime {
    fn is_over(&self) -> bool {
        *self.0.borrow() || self.0.has_changed().is_err()
    }

    async fn over(&self) {
        let _ = self.0.clone().wait_for(|over| *over).await;
    }
}

struct Current {
    model: Arc<NativeModel>,
    id: &'static str,
    acceleration: String,
}

struct Loading {
    id: u64,
    done: watch::Receiver<()>,
}

struct Transfer {
    id: u64,
    model: &'static str,
    progress: Arc<TransferProgress>,
    abort: AbortHandle,
    outcome: watch::Receiver<Option<Result<()>>>,
}

#[derive(Default)]
struct TransferProgress {
    downloaded: AtomicU64,
    verifying: AtomicBool,
}

struct State {
    current: Option<Current>,
    loading: Option<Loading>,
    downloading: Option<Transfer>,
    /// The model that "auto" runs on the CPU because the GPU it chose failed.
    auto_cpu_model: Option<&'static str>,
    active_transcriptions: usize,
    /// One native request at a time.
    operation: Option<u64>,
    closing: bool,
    lifetime: watch::Sender<bool>,
    unload_timeout: Option<Duration>,
    silence_retry_at: Option<Instant>,
    next_id: u64,
}

impl State {
    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn lifetime(&self) -> Lifetime {
        Lifetime(self.lifetime.subscribe())
    }

    fn is_downloading(&self, model: &str) -> bool {
        self.downloading
            .as_ref()
            .is_some_and(|transfer| transfer.model == model)
    }
}

enum Devices {
    Known(Vec<GpuDevice>),
    Unknown(Instant),
}

struct Inner {
    store: ModelStore,
    tagger: Tagger,
    state: Mutex<State>,
    devices: tokio::sync::Mutex<Option<Devices>>,
    unload_at: watch::Sender<Option<Instant>>,
}

pub(crate) struct SpeechService(Arc<Inner>);

/// The speech settings of one moment.
struct Preferences {
    model: &'static SpeechModel,
    acceleration: String,
    timeout: String,
}

fn unload_after(timeout: &str) -> Option<Duration> {
    let minutes = match timeout {
        "immediately" => 0,
        "min_2" => 2,
        "min_5" => 5,
        "min_10" => 10,
        "min_15" => 15,
        "hour_1" => 60,
        _ => return None,
    };
    Some(Duration::from_secs(minutes * 60))
}

/// A model that a recording uses. Giving the recording up stops the process, and the next
/// request loads the model again.
struct InUse<'a> {
    inner: &'a Arc<Inner>,
    model: Arc<NativeModel>,
    done: bool,
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.inner.forget(&self.model);
            self.model.stop();
        }
    }
}

/// The busy slot. Dropping it frees the slot at once, without waiting for native work.
struct Operation {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for Operation {
    fn drop(&mut self) {
        // A failed load or discarded stream can also leave no model to start the idle timer.
        self.inner.release_if_unloaded();
        let mut state = self.inner.state();
        if state.operation == Some(self.id) {
            state.operation = None;
        }
        self.inner.schedule_unload(&state, Duration::ZERO);
    }
}

struct Transcribing(Arc<Inner>);

impl Transcribing {
    fn start(inner: &Arc<Inner>) -> Self {
        inner.state().active_transcriptions += 1;
        Self(inner.clone())
    }
}

impl Drop for Transcribing {
    fn drop(&mut self) {
        self.0.state().active_transcriptions -= 1;
    }
}

/// Reserves the loading of a model. Others wait for `done` to be dropped.
struct LoadTicket {
    inner: Arc<Inner>,
    id: u64,
    _done: watch::Sender<()>,
}

impl Drop for LoadTicket {
    fn drop(&mut self) {
        let mut state = self.inner.state();
        if state
            .loading
            .as_ref()
            .is_some_and(|loading| loading.id == self.id)
        {
            state.loading = None;
        }
    }
}

struct TransferTicket {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for TransferTicket {
    fn drop(&mut self) {
        let mut state = self.inner.state();
        if state
            .downloading
            .as_ref()
            .is_some_and(|transfer| transfer.id == self.id)
        {
            state.downloading = None;
            self.inner.schedule_unload(&state, Duration::ZERO);
        }
    }
}

struct Load<'a> {
    path: &'a Path,
    model: &'static SpeechModel,
    acceleration: &'a str,
    vad_path: Option<&'a Path>,
    /// Loading ahead of a recording, and the unload time-out it was asked with.
    ahead: Option<&'a str>,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn schedule_unload(&self, state: &State, minimum: Duration) {
        let at = match (&state.current, state.unload_timeout) {
            (Some(_), Some(timeout)) if !state.closing => {
                Some(Instant::now() + timeout.max(minimum))
            }
            _ => None,
        };
        self.unload_at.send_replace(at);
    }

    fn forget(&self, model: &Arc<NativeModel>) {
        let mut state = self.state();
        if state
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.model, model))
        {
            state.current = None;
        }
    }

    async fn dispose_model(&self) {
        let current = self.state().current.take();
        if let Some(current) = current {
            current.model.dispose().await;
        }
    }

    async fn unload_model(&self) {
        self.state().lifetime.send_replace(true);
        self.state().lifetime = watch::Sender::new(false);
        self.dispose_model().await;
    }

    fn release_if_unloaded(&self) {
        if self.state().current.is_none() {
            self.tagger.release();
        }
    }

    fn exclusive(
        self: &Arc<Self>,
        operation: &'static str,
        blocked_by: impl FnOnce(&State) -> bool,
    ) -> Result<Operation> {
        let mut state = self.state();
        if state.closing || state.operation.is_some() || blocked_by(&state) {
            return Err(SpeechError::Busy(operation));
        }
        let id = state.new_id();
        state.operation = Some(id);
        Ok(Operation {
            inner: self.clone(),
            id,
        })
    }

    fn preferences(&self, settings: &SettingsStore) -> Preferences {
        let settings = settings.get();
        let text = |key: &str, default: &str| {
            settings
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(default)
                .to_owned()
        };
        let model = text("speechModelId", "");
        let acceleration = text("speechAcceleration", "auto");
        let timeout = text("speechModelUnloadTimeout", "min_15");
        let mut state = self.state();
        if state.auto_cpu_model != Some(model.as_str()) || acceleration != "auto" {
            state.auto_cpu_model = None;
        }
        let unload_timeout = unload_after(&timeout);
        if state.unload_timeout != unload_timeout {
            state.unload_timeout = unload_timeout;
            self.schedule_unload(&state, Duration::ZERO);
        }
        Preferences {
            model: catalog::find_or_default(&model),
            acceleration,
            timeout,
        }
    }

    async fn installed_model(&self, model: &'static SpeechModel) -> Result<PathBuf> {
        self.store
            .installed_path(&model.file())
            .await
            .ok_or_else(|| SpeechError::ModelNotFound(model.id.clone()))
    }

    async fn gpu_devices(&self) -> Vec<GpuDevice> {
        let mut known = self.devices.lock().await;
        match &*known {
            Some(Devices::Known(devices)) => return devices.clone(),
            Some(Devices::Unknown(until)) if Instant::now() < *until => return Vec::new(),
            _ => {}
        }
        match super::native_model::gpu_devices().await {
            Ok(devices) => {
                *known = Some(Devices::Known(devices.clone()));
                devices
            }
            Err(error) => {
                eprintln!("speech: GPU devices could not be listed: {error}");
                *known = Some(Devices::Unknown(Instant::now() + Duration::from_secs(60)));
                Vec::new()
            }
        }
    }

    /// Silero, from the disk or downloaded within `limit`.
    async fn fetch_silence_model(&self, limit: Duration) -> Option<PathBuf> {
        let silero = catalog::silero();
        let ignore: OnProgress = Arc::new(|_| {});
        let fetched = tokio::time::timeout(limit, self.store.download(&silero, ignore)).await;
        let path = fetched.ok().and_then(std::result::Result::ok);
        self.state().silence_retry_at = match path {
            Some(_) => None,
            None => Some(Instant::now() + SILENCE_RETRY),
        };
        if path.is_none() {
            eprintln!("Silero unavailable; using raw audio with bounded ASR processing.");
        }
        path
    }

    async fn silence_model(
        &self,
        model: &NativeModel,
        options: &TranscriptionOptions,
        native_streaming: bool,
    ) -> Option<String> {
        if !options.silence_filtering && (native_streaming || model.supports_long_form) {
            return None;
        }
        let (waiting, downloading) = {
            let state = self.state();
            let waiting = state
                .silence_retry_at
                .is_some_and(|until| Instant::now() < until);
            (waiting, state.downloading.is_some())
        };
        let path = if waiting {
            None
        } else if downloading {
            // A model's download already fetches Silero into the same partial file.
            self.store.installed_path(&catalog::silero()).await
        } else {
            self.fetch_silence_model(Duration::from_secs(15)).await
        };
        path.map(|path| path.to_string_lossy().into_owned())
    }

    async fn load_model(
        self: &Arc<Self>,
        load: Load<'_>,
        lifetime: &Lifetime,
        operation: &'static str,
    ) -> Result<Arc<NativeModel>> {
        let stopped = || SpeechError::operation(operation, "Speech process stopped.");
        let (ticket, acceleration) = loop {
            let mut pending = {
                let mut state = self.state();
                let acceleration = if load.acceleration == "auto"
                    && state.auto_cpu_model == Some(&load.model.id)
                {
                    "cpu"
                } else {
                    load.acceleration
                };
                match &state.loading {
                    Some(loading) => loading.done.clone(),
                    None => {
                        if lifetime.is_over() {
                            return Err(stopped());
                        }
                        if let Some(current) = &state.current
                            && current.id == load.model.id
                            && current.acceleration == acceleration
                        {
                            let model = current.model.clone();
                            self.schedule_after_load(&state, load.ahead);
                            return Ok(model);
                        }
                        // Loading ahead holds no slot, so it must not replace the worker that a
                        // recording is using.
                        if load.ahead.is_some() && (state.closing || state.operation.is_some()) {
                            return Err(SpeechError::Busy("model preparation"));
                        }
                        let id = state.new_id();
                        let (done, waiting) = watch::channel(());
                        state.loading = Some(Loading { id, done: waiting });
                        let ticket = LoadTicket {
                            inner: self.clone(),
                            id,
                            _done: done,
                        };
                        break (ticket, acceleration);
                    }
                }
            };
            // The next look decides whether that load was the wanted one.
            while pending.changed().await.is_ok() {}
        };
        self.dispose_model().await;
        let loaded = tokio::select! {
            () = lifetime.over() => return Err(stopped()),
            loaded = NativeModel::load(load.path, acceleration, load.vad_path) => {
                loaded.map_err(|error| SpeechError::operation(operation, error))?
            }
        };
        let loaded = Arc::new(loaded);
        let accepted = {
            let mut state = self.state();
            let accepted = !state.closing && !lifetime.is_over();
            if accepted {
                state.current = Some(Current {
                    model: loaded.clone(),
                    id: &load.model.id,
                    acceleration: acceleration.to_owned(),
                });
                self.schedule_after_load(&state, load.ahead);
            }
            accepted
        };
        if !accepted {
            loaded.dispose().await;
            return Err(stopped());
        }
        drop(ticket);
        Ok(loaded)
    }

    fn schedule_after_load(&self, state: &State, ahead: Option<&str>) {
        let keep = ahead == Some("immediately")
            && state.unload_timeout == Some(Duration::ZERO)
            && state.operation.is_none()
            && state.active_transcriptions == 0;
        let minimum = if keep {
            PREPARED_MODEL_IDLE
        } else {
            Duration::ZERO
        };
        self.schedule_unload(state, minimum);
    }

    /// English transcripts go through the clean-up tagger when it is installed and answers in
    /// time; anything else keeps the word-list filler removal.
    async fn finalize(
        &self,
        text: &str,
        options: &TranscriptionOptions,
        language: Option<&str>,
        model: &SpeechModel,
        terms: &[String],
    ) -> String {
        if !options.remove_filler_words {
            return js::trim(text).to_owned();
        }
        let cue = js::trim(options.correction_word.as_deref().unwrap_or_default());
        let is_english = language
            .and_then(|language| language.split(['-', '_']).next())
            .is_some_and(|base| base.to_lowercase() == "en");
        if is_english {
            let asr = if model.id.to_ascii_lowercase().contains("parakeet") {
                cleanup::Asr::Parakeet
            } else {
                cleanup::Asr::Qwen3
            };
            let terms: Vec<String> = options
                .hints
                .iter()
                .chain(terms)
                .cloned()
                .chain([cue.to_owned()])
                .collect();
            // The correction cue is kept for the separately consented clean-up.
            if let Some(cleaned) = self.tagger.clean(text, asr, &terms).await
                && words::count_cue(&cleaned, cue) == words::count_cue(text, cue)
            {
                return js::trim(&cleaned).to_owned();
            }
        }
        let filtered = words::remove_fillers(text, language, options.correction_word.as_deref());
        js::trim(&filtered).to_owned()
    }
}

/// What a recording is transcribed with, apart from the model.
struct Plan {
    language: String,
    dictionary: Vec<words::CustomWord>,
    terms: Vec<String>,
    recognition: Vec<String>,
}

impl Plan {
    fn new(model: &SpeechModel, options: &TranscriptionOptions) -> Self {
        let dictionary = words::normalize(&options.custom_words);
        let terms: Vec<String> = dictionary.iter().map(|word| word.term.clone()).collect();
        Self {
            language: model.effective_language(&options.language).to_owned(),
            recognition: words::recognition_words(&options.hints, &terms),
            dictionary,
            terms,
        }
    }

    /// The capability guarantees a vocabulary for plain transcription, not for translation.
    fn uses_vocabulary(&self, model: &NativeModel, translate: bool) -> bool {
        model.supports_vocabulary && !translate && !self.recognition.is_empty()
    }

    fn recording(
        &self,
        model: &NativeModel,
        translate: bool,
        options: &TranscriptionOptions,
        vad_path: Option<&str>,
    ) -> RecordingOptions {
        RecordingOptions {
            language: catalog::native_language(&model.languages, &self.language),
            translate_to_english: translate,
            vocabulary: if self.uses_vocabulary(model, translate) {
                self.recognition.clone()
            } else {
                Vec::new()
            },
            filter_silence: options.silence_filtering,
            vad_path: vad_path.map(str::to_owned),
        }
    }

    fn corrector(&self, model: &NativeModel, translate: bool) -> Corrector {
        let fuzzy = if self.uses_vocabulary(model, translate) {
            &[]
        } else {
            self.terms.as_slice()
        };
        Corrector::new(fuzzy, &self.dictionary)
    }

    fn spoken(&self, translate: bool) -> Option<&str> {
        if translate {
            Some("en")
        } else {
            (self.language != "auto").then_some(self.language.as_str())
        }
    }
}

/// Auto placement may land on a GPU the library cannot really run; one retry on the CPU recovers
/// it. A GPU the person chose, and the CPU itself, report the error.
fn can_retry_on_cpu(acceleration: &str, model: &NativeModel) -> bool {
    acceleration == "auto" && !model.is_on_cpu()
}

fn require_supported() -> Result<()> {
    if libraries::can_transcribe() {
        Ok(())
    } else {
        Err(SpeechError::Unsupported)
    }
}

async fn unload_when_idle(inner: Weak<Inner>, mut deadline: watch::Receiver<Option<Instant>>) {
    loop {
        let at = *deadline.borrow_and_update();
        if let Some(at) = at {
            let changed = tokio::time::timeout_at(at, deadline.changed()).await;
            match changed {
                Ok(Ok(())) => continue,
                Ok(Err(_)) => return,
                Err(_) => {}
            }
            let Some(inner) = inner.upgrade() else { return };
            {
                let state = inner.state();
                if state.operation.is_some()
                    || state.active_transcriptions > 0
                    || state.loading.is_some()
                {
                    inner.schedule_unload(&state, Duration::from_secs(1));
                    continue;
                }
            }
            inner.dispose_model().await;
            inner.tagger.release();
        }
        if deadline.changed().await.is_err() {
            return;
        }
    }
}

impl SpeechService {
    pub fn new(state_dir: &Path) -> Self {
        let (unload_at, _) = watch::channel(None);
        Self(Arc::new(Inner {
            store: ModelStore::open(state_dir),
            tagger: Tagger::new(state_dir),
            state: Mutex::new(State {
                current: None,
                loading: None,
                downloading: None,
                auto_cpu_model: None,
                active_transcriptions: 0,
                operation: None,
                closing: false,
                lifetime: watch::Sender::new(false),
                unload_timeout: unload_after("min_15"),
                silence_retry_at: None,
                next_id: 0,
            }),
            devices: tokio::sync::Mutex::default(),
            unload_at,
        }))
    }

    /// Starts the timer that unloads an idle model.
    pub fn start(&self) {
        let deadline = self.0.unload_at.subscribe();
        tokio::spawn(unload_when_idle(Arc::downgrade(&self.0), deadline));
    }

    pub fn store(&self) -> &ModelStore {
        &self.0.store
    }

    /// Stops every worker; none is started any more.
    pub async fn close(&self) {
        {
            let mut state = self.0.state();
            state.closing = true;
            self.0.schedule_unload(&state, Duration::ZERO);
            state.lifetime.send_replace(true);
            if let Some(transfer) = state.downloading.take() {
                transfer.abort.abort();
            }
        }
        self.0.dispose_model().await;
        self.0.tagger.close().await;
    }

    pub async fn status(&self, settings: &SettingsStore) -> Value {
        let inner = &self.0;
        let preferences = inner.preferences(settings);
        if !libraries::can_transcribe() {
            let (platform, architecture) = catalog::platform();
            return json!({
                "supported": false,
                "reason": format!(
                    "voice transcription is not available on {platform}-{architecture}"
                ),
            });
        }
        let model = preferences.model;
        let ready = inner.store.is_ready(&model.file());
        let devices = inner.gpu_devices().await;
        let state = inner.state();
        let auto_uses_cpu = devices.is_empty()
            || state.auto_cpu_model == Some(&model.id)
            || state.current.as_ref().is_some_and(|current| {
                current.id == model.id
                    && current.acceleration == "auto"
                    && current.model.is_on_cpu()
            });
        let on_cpu = preferences.acceleration == "cpu"
            || (preferences.acceleration == "auto" && auto_uses_cpu);
        json!({
            "supported": true,
            "state": if state.active_transcriptions > 0 {
                "transcribing"
            } else if ready {
                "ready"
            } else {
                "missing-model"
            },
            "modelId": model.id,
            "model": model.name,
            "size": model.size,
            "supportsStreaming": model.supports_streaming,
            "supportsBufferedStreaming": true,
            "supportsModelLinking": true,
            "supportsStreamPcm16": true,
            "supportsConcurrentPreparation": true,
            "supportsTranslation": model.supports_translation,
            "languages": model.languages,
            "supportsLanguageDetection": model.supports_language_detection,
            "acceleration": preferences.acceleration,
            "benchmarkTier": if on_cpu { "cpu" } else { "accelerated" },
            "modelUnloadTimeout": preferences.timeout,
            "modelLoadState": if state.operation.is_some() || state.loading.is_some() {
                "busy"
            } else if state.current.is_some() {
                "loaded"
            } else {
                "unloaded"
            },
            "gpuDevices": devices,
        })
    }

    /// The catalog with what is installed here.
    pub fn models(&self, settings: &SettingsStore, include_benchmarks: bool) -> Vec<Value> {
        let selected = self.0.preferences(settings).model;
        catalog::models()
            .iter()
            .map(|model| {
                let file = model.file();
                let ready = self.0.store.is_ready(&file);
                let linked_from = self.0.store.linked_from(&file).filter(|_| ready);
                let transfer = {
                    let state = self.0.state();
                    let transfer = state.downloading.as_ref();
                    transfer
                        .filter(|transfer| transfer.model == model.id)
                        .map(|transfer| transfer.progress.clone())
                };
                let mut entry = json!({
                    "id": model.id,
                    "name": model.name,
                    "description": model.description,
                    "size": model.size,
                    "languages": model.languages,
                    "accuracy": 0,
                    "speed": 0,
                });
                if include_benchmarks {
                    entry["benchmark"] = json!({
                        "accuracy": model.benchmark.accuracy,
                        "secondsPer30s": model.benchmark.seconds_per_30s.accelerated,
                        "cpuSecondsPer30s": model.benchmark.seconds_per_30s.cpu,
                    });
                }
                entry["recommended"] = json!(model.recommended);
                entry["supportsStreaming"] = json!(model.supports_streaming);
                entry["supportsLanguageDetection"] = json!(model.supports_language_detection);
                entry["supportsTranslation"] = json!(model.supports_translation);
                entry["active"] = json!(ready && selected.id == model.id);
                entry["state"] = json!(match &transfer {
                    Some(transfer) if transfer.verifying.load(Ordering::Relaxed) => "verifying",
                    Some(_) => "downloading",
                    None if ready => "installed",
                    None => "downloadable",
                });
                if let Some(transfer) = &transfer {
                    entry["downloaded"] = json!(transfer.downloaded.load(Ordering::Relaxed));
                }
                if let Some(linked_from) = linked_from.filter(|origin| !origin.is_empty()) {
                    entry["linkedFrom"] = json!(linked_from);
                }
                entry
            })
            .collect()
    }

    /// The running download of `id`, started if there is none.
    fn transfer(&self, id: &str) -> Result<watch::Receiver<Option<Result<()>>>> {
        let model = catalog::find(id).ok_or_else(|| SpeechError::ModelNotFound(id.to_owned()))?;
        let mut state = self.0.state();
        let is_blocked = match &state.downloading {
            Some(transfer) => transfer.model != id,
            None => state.operation.is_some(),
        };
        if state.closing || is_blocked {
            return Err(SpeechError::Busy("model download"));
        }
        if let Some(transfer) = &state.downloading {
            return Ok(transfer.outcome.clone());
        }
        let id = state.new_id();
        let progress = Arc::new(TransferProgress::default());
        let (finished, outcome) = watch::channel(None);
        let (inner, shown) = (self.0.clone(), progress.clone());
        let task = tokio::spawn(async move {
            // Gone before `finished` tells anyone, also when the download is cancelled.
            let ticket = TransferTicket {
                inner: inner.clone(),
                id,
            };
            let report: OnProgress = Arc::new(move |progress| match progress {
                Progress::Downloaded(bytes) => {
                    shown.downloaded.store(bytes, Ordering::Relaxed);
                    shown.verifying.store(false, Ordering::Relaxed);
                }
                Progress::Verifying => shown.verifying.store(true, Ordering::Relaxed),
            });
            let file = model.file();
            let result = tokio::try_join!(
                async {
                    let download = inner.store.download(&file, report).await;
                    download.map_err(|error| SpeechError::operation("model download", error))
                },
                async {
                    let limit = Duration::from_secs(2 * 60);
                    Ok(inner.fetch_silence_model(limit).await)
                }
            );
            drop(ticket);
            finished.send_replace(Some(result.map(|_| ())));
        });
        state.downloading = Some(Transfer {
            id,
            model: &model.id,
            progress,
            abort: task.abort_handle(),
            outcome: outcome.clone(),
        });
        Ok(outcome)
    }

    /// Downloads a model; true when somebody cancelled it.
    pub async fn download(&self, id: &str) -> Result<bool> {
        require_supported()?;
        let mut outcome = self.transfer(id)?;
        let outcome = match outcome.wait_for(Option::is_some).await {
            Ok(outcome) => outcome.clone(),
            Err(_) => return Ok(true),
        };
        outcome.unwrap_or(Ok(())).map(|()| false)
    }

    pub async fn cancel_download(&self, id: &str) {
        let running = {
            let state = self.0.state();
            state
                .downloading
                .as_ref()
                .filter(|transfer| transfer.model == id)
                .map(|transfer| (transfer.abort.clone(), transfer.outcome.clone()))
        };
        if let Some((abort, mut outcome)) = running {
            abort.abort();
            let _ = outcome.wait_for(Option::is_some).await;
        }
    }

    pub async fn select_model(&self, settings: &SettingsStore, id: &str) -> Result<()> {
        const OPERATION: &str = "model selection";
        let _slot = self
            .0
            .exclusive(OPERATION, |state| state.is_downloading(id))?;
        if !catalog::find(id).is_some_and(|model| self.0.store.is_ready(&model.file())) {
            return Err(SpeechError::ModelNotFound(id.to_owned()));
        }
        self.0.unload_model().await;
        write_settings(settings, OPERATION, "speechModelId", id).await
    }

    pub async fn remove_model(&self, settings: &SettingsStore, id: &str) -> Result<()> {
        const OPERATION: &str = "model removal";
        let _slot = self
            .0
            .exclusive(OPERATION, |state| state.downloading.is_some())?;
        let selected = self.0.preferences(settings).model;
        let model = catalog::find(id).ok_or_else(|| SpeechError::ModelNotFound(id.to_owned()))?;
        let loading = {
            let state = self.0.state();
            state.loading.as_ref().map(|loading| loading.done.clone())
        };
        if let Some(mut loading) = loading {
            while loading.changed().await.is_ok() {}
        }
        let is_loaded = {
            let state = self.0.state();
            state
                .current
                .as_ref()
                .is_some_and(|current| current.id == id)
        };
        if is_loaded {
            self.0.dispose_model().await;
        }
        self.0
            .store
            .remove(&model.file())
            .await
            .map_err(|error| SpeechError::operation(OPERATION, error))?;
        if selected.id != id {
            return Ok(());
        }
        let replacement = catalog::models()
            .iter()
            .find(|candidate| candidate.id != id && self.0.store.is_ready(&candidate.file()));
        match replacement {
            Some(next) => write_settings(settings, OPERATION, "speechModelId", &next.id).await,
            None => Ok(()),
        }
    }

    /// Uses catalog model files already on this machine, from a file or folder path.
    pub async fn link_models(&self, settings: &SettingsStore, source: &str) -> Result<()> {
        const OPERATION: &str = "model linking";
        require_supported()?;
        let selected = self.0.preferences(settings).model;
        let linked = {
            let _slot = self
                .0
                .exclusive(OPERATION, |state| state.downloading.is_some())?;
            let files = catalog::models().iter().map(SpeechModel::file).collect();
            self.0
                .store
                .link(files, source.to_owned())
                .await
                .map_err(|error| SpeechError::operation(OPERATION, error))?
        };
        let Some(first) = linked.first() else {
            return Err(SpeechError::ModelNotFound(source.to_owned()));
        };
        if self.0.store.is_ready(&selected.file()) {
            return Ok(());
        }
        write_settings(settings, OPERATION, "speechModelId", &first.id).await
    }

    pub async fn update_acceleration(&self, settings: &SettingsStore, value: &str) -> Result<()> {
        write_settings(
            settings,
            "acceleration update",
            "speechAcceleration",
            value,
        )
        .await
    }

    pub async fn update_unload_timeout(
        &self,
        settings: &SettingsStore,
        value: &str,
    ) -> Result<()> {
        write_settings(
            settings,
            "model unload timeout update",
            "speechModelUnloadTimeout",
            value,
        )
        .await
    }

    pub async fn unload(&self) -> Result<()> {
        let slot = self.0.exclusive("model unload", |_| false)?;
        require_supported()?;
        // A client that leaves does not keep the model from being unloaded.
        let inner = self.0.clone();
        let unloaded = tokio::spawn(async move {
            inner.unload_model().await;
            drop(slot);
        });
        let _ = unloaded.await;
        Ok(())
    }

    /// Loads the selected model and Silero when installed, ahead of a recording. It holds no busy
    /// slot, so a recording that starts meanwhile joins the same load.
    pub async fn prepare(&self, settings: &SettingsStore) -> Result<()> {
        const OPERATION: &str = "model preparation";
        // Selecting a model ends the old load before it saves the new choice.
        let lifetime = {
            let state = self.0.state();
            if state.operation.is_some() {
                return Err(SpeechError::Busy(OPERATION));
            }
            state.lifetime()
        };
        let Preferences {
            model,
            acceleration,
            timeout,
        } = self.0.preferences(settings);
        require_supported()?;
        {
            let state = self.0.state();
            if state.closing || state.is_downloading(&model.id) {
                return Ok(());
            }
        }
        let path = self.0.installed_model(model).await?;
        let vad_path = self.0.store.installed_path(&catalog::silero()).await;
        // A client that leaves must not end a load that a recording may be waiting for.
        let (inner, over) = (self.0.clone(), lifetime.clone());
        let load = tokio::spawn(async move {
            let load = Load {
                path: &path,
                model,
                acceleration: &acceleration,
                vad_path: vad_path.as_deref(),
                ahead: Some(&timeout),
            };
            let result = tokio::time::timeout(
                Duration::from_secs(2 * 60),
                inner.load_model(load, &lifetime, OPERATION),
            )
            .await
            .unwrap_or_else(|_| Err(SpeechError::operation(OPERATION, "It timed out.")));
            if result.is_err() && inner.state().operation.is_none() {
                inner.release_if_unloaded();
            }
            result.map(|_| ())
        });
        let result = load
            .await
            .unwrap_or_else(|error| Err(SpeechError::operation(OPERATION, error)));
        if over.is_over() { Ok(()) } else { result }
    }

    pub async fn transcribe(
        &self,
        settings: &SettingsStore,
        audio: &[u8],
        encoding: Encoding,
        options: &TranscriptionOptions,
    ) -> Result<String> {
        const LOAD: &str = "model preparation";
        let inner = &self.0;
        let preferences = inner.preferences(settings);
        let model = preferences.model;
        let slot = inner.exclusive("transcription", |state| state.is_downloading(&model.id))?;
        require_supported()?;
        let pcm = decode_pcm(audio, encoding)
            .ok_or(SpeechError::InvalidAudio("audio must be 16 kHz mono PCM"))?;
        let active = Transcribing::start(inner);
        let plan = Plan::new(model, options);
        let translate = options.translate_to_english
            && model.supports_translation
            && plan.language != "en";
        let path = inner.installed_model(model).await?;
        let load = |acceleration| Load {
            path: &path,
            model,
            acceleration,
            vad_path: None,
            ahead: None,
        };
        let lifetime = inner.state().lifetime();
        let mut loaded = inner
            .load_model(load(&preferences.acceleration), &lifetime, LOAD)
            .await?;
        let vad_path = inner.silence_model(&loaded, options, false).await;
        let mut result = inner
            .run(&loaded, &pcm, &plan.recording(&loaded, translate, options, vad_path.as_deref()))
            .await;
        if result.is_err() && can_retry_on_cpu(&preferences.acceleration, &loaded) {
            let lifetime = inner.state().lifetime();
            loaded = inner.load_model(load("cpu"), &lifetime, LOAD).await?;
            inner.state().auto_cpu_model = Some(&model.id);
            let recording = plan.recording(&loaded, translate, options, vad_path.as_deref());
            result = inner.run(&loaded, &pcm, &recording).await;
        }
        let text = plan.corrector(&loaded, translate).correct(&result?);
        let text = inner
            .finalize(&text, options, plan.spoken(translate), model, &plan.terms)
            .await;
        drop(active);
        drop(slot);
        Ok(text)
    }

    /// Starts a live transcription. It holds the busy slot until it is dropped.
    pub async fn start_stream(
        &self,
        settings: &SettingsStore,
        options: TranscriptionOptions,
        encoding: Encoding,
        partial_text: bool,
    ) -> Result<SpeechStream> {
        require_supported()?;
        let inner = &self.0;
        let lifetime = inner.state().lifetime();
        let mut guard = StreamGuard {
            slot: Some(inner.exclusive(STREAM, |_| false)?),
            active: Some(Transcribing::start(inner)),
            inner: inner.clone(),
            model: None,
            started: false,
            finished: false,
        };
        let preferences = inner.preferences(settings);
        let model = preferences.model;
        if inner.state().is_downloading(&model.id) {
            return Err(SpeechError::Busy(STREAM));
        }
        let plan = Plan::new(model, &options);
        let path = inner.installed_model(model).await?;
        let silero = inner.store.installed_path(&catalog::silero()).await;
        let load = Load {
            path: &path,
            model,
            acceleration: &preferences.acceleration,
            vad_path: silero.as_deref(),
            ahead: None,
        };
        let loaded = inner.load_model(load, &lifetime, STREAM).await?;
        guard.model = Some(loaded.clone());
        let vad_path = inner
            .silence_model(&loaded, &options, loaded.supports_streaming)
            .await;
        let mut stream = SpeechStream {
            corrector: plan.corrector(&loaded, false),
            guard,
            loaded,
            lifetime,
            model,
            path,
            acceleration: preferences.acceleration,
            plan,
            options,
            encoding,
            partial_text,
            vad_path,
            translate: false,
            received: Vec::new(),
            retried_on_cpu: false,
            revision_base: 0,
            last_native_revision: 0,
        };
        if let Err(cause) = stream.begin().await {
            stream.recover_on_cpu(cause).await?;
        }
        Ok(stream)
    }
}

async fn write_settings(
    settings: &SettingsStore,
    operation: &'static str,
    key: &str,
    value: &str,
) -> Result<()> {
    let patch = Map::from_iter([(key.to_owned(), json!(value))]);
    settings
        .update(&patch, None)
        .await
        .map(|_| ())
        .map_err(|error| SpeechError::operation(operation, error.to_wire(&settings.path())))
}

impl Inner {
    async fn run(
        self: &Arc<Self>,
        model: &Arc<NativeModel>,
        pcm: &[f32],
        options: &RecordingOptions,
    ) -> Result<String> {
        let mut guard = InUse {
            inner: self,
            model: model.clone(),
            done: false,
        };
        let text = model
            .transcribe(pcm, options)
            .await
            .map_err(|error| SpeechError::operation("inference", error))?;
        guard.done = true;
        Ok(text)
    }
}

const STREAM: &str = "streaming transcription";

/// What a live transcription holds. Dropping it resets the model, or stops its process when the
/// reset fails, and only then frees the busy slot.
struct StreamGuard {
    inner: Arc<Inner>,
    model: Option<Arc<NativeModel>>,
    started: bool,
    finished: bool,
    active: Option<Transcribing>,
    slot: Option<Operation>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        let (active, slot) = (self.active.take(), self.slot.take());
        let Some(model) = self.model.take().filter(|_| !self.finished) else {
            return;
        };
        let (inner, started) = (self.inner.clone(), self.started);
        tokio::spawn(async move {
            let reset = started
                && tokio::time::timeout(Duration::from_millis(2500), model.reset())
                    .await
                    .is_ok_and(|reset| reset.is_ok());
            if !reset {
                inner.forget(&model);
                model.dispose().await;
            }
            drop(active);
            drop(slot);
        });
    }
}

pub(crate) struct SpeechStream {
    guard: StreamGuard,
    loaded: Arc<NativeModel>,
    lifetime: Lifetime,
    model: &'static SpeechModel,
    path: PathBuf,
    acceleration: String,
    plan: Plan,
    options: TranscriptionOptions,
    encoding: Encoding,
    partial_text: bool,
    vad_path: Option<String>,
    corrector: Corrector,
    translate: bool,
    /// Kept so that a restart on the CPU can replay it.
    received: Vec<Vec<f32>>,
    retried_on_cpu: bool,
    /// Revisions stay monotonic for the client when a restarted worker counts from one again.
    revision_base: u64,
    last_native_revision: u64,
}

impl SpeechStream {
    async fn begin(&mut self) -> Result<()> {
        self.translate = self.options.translate_to_english
            && !self.loaded.supports_streaming
            && self.loaded.supports_translation
            && self.plan.language != "en";
        let recording = self.plan.recording(
            &self.loaded,
            self.translate,
            &self.options,
            self.vad_path.as_deref(),
        );
        self.loaded
            .begin(&recording)
            .await
            .map_err(|error| SpeechError::operation(STREAM, error))?;
        self.corrector = self.plan.corrector(&self.loaded, self.translate);
        self.guard.started = true;
        Ok(())
    }

    async fn recover_on_cpu(&mut self, cause: SpeechError) -> Result<Option<Update>> {
        self.guard.started = false;
        if self.lifetime.is_over()
            || self.retried_on_cpu
            || !can_retry_on_cpu(&self.acceleration, &self.loaded)
        {
            return Err(cause);
        }
        self.retried_on_cpu = true;
        let inner = self.guard.inner.clone();
        inner.forget(&self.loaded);
        self.loaded.dispose().await;
        if self.lifetime.is_over() {
            return Err(cause);
        }
        let load = Load {
            path: &self.path,
            model: self.model,
            acceleration: "cpu",
            vad_path: None,
            ahead: None,
        };
        self.loaded = inner.load_model(load, &self.lifetime, STREAM).await?;
        inner.state().auto_cpu_model = Some(&self.model.id);
        self.guard.model = Some(self.loaded.clone());
        self.begin().await?;
        let mut update = None;
        for chunk in &self.received {
            if self.lifetime.is_over() {
                return Err(SpeechError::operation(STREAM, "Speech stream is closed."));
            }
            let fed = self.loaded.feed(chunk).await;
            update = Some(fed.map_err(|error| SpeechError::operation(STREAM, error))?);
        }
        Ok(update)
    }

    fn require_ready(&self) -> Result<()> {
        if self.guard.finished || !self.guard.started || self.lifetime.is_over() {
            return Err(SpeechError::operation(STREAM, "Speech stream is not ready."));
        }
        Ok(())
    }

    /// Adds a piece of audio and answers with the text so far, if it changed.
    pub async fn feed(&mut self, bytes: &[u8]) -> Result<Update> {
        self.require_ready()?;
        if bytes.len() > MAX_CHUNK_BYTES {
            return Err(SpeechError::InvalidAudio(
                "Speech stream audio limit exceeded.",
            ));
        }
        let pcm = decode_pcm(bytes, self.encoding)
            .ok_or(SpeechError::InvalidAudio("audio must be 16 kHz mono PCM"))?;
        let fed = self.loaded.feed(&pcm).await;
        self.received.push(pcm);
        let update = match fed {
            Ok(update) => Some(update),
            Err(cause) => {
                let update = self
                    .recover_on_cpu(SpeechError::operation(STREAM, cause))
                    .await?;
                self.revision_base += self.last_native_revision;
                self.last_native_revision = 0;
                update
            }
        };
        if let Some(update) = &update {
            self.last_native_revision = update.revision;
        }
        let text = update
            .and_then(|update| update.text)
            .filter(|_| self.partial_text)
            .map(|text| PartialText {
                committed: self.corrector.correct(&text.committed),
                tentative: self.corrector.correct(&text.tentative),
            });
        Ok(Update {
            revision: self.revision_base + self.last_native_revision,
            text,
        })
    }

    pub async fn finish(&mut self) -> Result<String> {
        self.require_ready()?;
        let text = match self.finish_native().await {
            Ok(text) => text,
            Err(cause) => {
                self.guard.started = false;
                return Err(cause);
            }
        };
        self.guard.finished = true;
        let text = self.corrector.correct(&text);
        let spoken = self.plan.spoken(self.translate);
        let inner = &self.guard.inner;
        Ok(inner
            .finalize(&text, &self.options, spoken, self.model, &self.plan.terms)
            .await)
    }

    async fn finish_native(&mut self) -> Result<String> {
        let failed = |error| SpeechError::operation(STREAM, error);
        match self.loaded.finish().await {
            Ok(text) => Ok(text),
            Err(cause) => {
                let cause = failed(cause);
                self.recover_on_cpu(cause.clone()).await?;
                if self.lifetime.is_over() {
                    return Err(cause);
                }
                self.loaded.finish().await.map_err(failed)
            }
        }
    }
}
