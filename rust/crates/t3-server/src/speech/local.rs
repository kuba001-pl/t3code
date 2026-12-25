//! Voices that run on this environment, and the model that times their words
//! (`LocalSpeechSynthesis.ts`).

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde_json::{Map, Value, json};
use t3_speech_native::audio::Audio;
use tokio::sync::{OwnedMutexGuard, mpsc, watch};
use tokio::task::AbortHandle;

use super::cloud::{Part, Reason, SpokenPcm, SynthesisRequest};
use super::js;
use super::local_catalog::{self as catalog, LocalModel, Runtime, WORD_TIMING};
use super::store::{ModelFile, ModelStore, OnProgress, Progress};
use super::synthesis_audio::{Line, sentence_spans, supertonic_text};
use super::synthesis_worker::{Align, CANCEL, Load, Request, Speak};
use super::worker::{Message, Worker, WorkerError, WorkerOptions, samples_to_bytes};

const UNLOAD_AFTER: Duration = Duration::from_secs(10 * 60);
/// Written last, so that a folder without it is an unpacking that did not end.
const COMPLETE: &str = ".t3-complete";

#[derive(Clone, Debug)]
pub(crate) enum InstallError {
    /// No such model, or nothing to link.
    NotFound,
    Unsupported,
    Busy,
    Failed(String),
}

fn failed(cause: impl std::fmt::Display) -> InstallError {
    InstallError::Failed(cause.to_string())
}

#[derive(Default)]
struct TransferProgress {
    /// Fixed once the install knows which files it needs, so that finishing one does not
    /// shrink it.
    size: AtomicU64,
    runtime: AtomicU64,
    model: AtomicU64,
    verifying: AtomicBool,
}

type Outcome = Option<Result<(), InstallError>>;

struct Transfer {
    model: String,
    progress: Arc<TransferProgress>,
    abort: AbortHandle,
    outcome: watch::Receiver<Outcome>,
}

/// Held by the running install. Its end is known only after nothing shows the install any more.
struct Ticket {
    inner: Arc<Inner>,
    finished: watch::Sender<Outcome>,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.inner.installs().transfer = None;
    }
}

#[derive(Default)]
struct Installs {
    transfer: Option<Transfer>,
    /// A removal deletes the shared library and a link replaces files, so neither may overlap
    /// an install or the other.
    changing: bool,
    closed: bool,
    /// Every worker that may still run, to stop them without waiting for their requests.
    workers: Vec<Weak<Worker>>,
}

struct Loaded {
    model: &'static str,
    worker: Arc<Worker>,
    languages: Vec<String>,
}

/// A worker, for whoever holds the lock. An unused one stops after ten minutes.
#[derive(Default)]
struct Slot {
    loaded: Arc<tokio::sync::Mutex<Option<Loaded>>>,
    uses: Arc<AtomicU64>,
}

struct InUse {
    loaded: OwnedMutexGuard<Option<Loaded>>,
    slot: Arc<tokio::sync::Mutex<Option<Loaded>>>,
    uses: Arc<AtomicU64>,
}

impl Slot {
    async fn take(&self) -> InUse {
        InUse {
            loaded: self.loaded.clone().lock_owned().await,
            slot: self.loaded.clone(),
            uses: self.uses.clone(),
        }
    }
}

impl InUse {
    async fn unload(&mut self) {
        if let Some(loaded) = self.loaded.take() {
            loaded.worker.dispose().await;
        }
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        let (slot, uses) = (self.slot.clone(), self.uses.clone());
        let use_ = uses.fetch_add(1, Ordering::Relaxed) + 1;
        if self.loaded.is_none() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(UNLOAD_AFTER).await;
            if uses.load(Ordering::Relaxed) == use_ {
                let mut loaded = slot.lock().await;
                if uses.load(Ordering::Relaxed) == use_
                    && let Some(loaded) = loaded.take()
                {
                    loaded.worker.dispose().await;
                }
            }
        });
    }
}

struct Inner {
    store: ModelStore,
    runtime: Result<&'static Runtime, String>,
    runtime_directory: PathBuf,
    /// The library unpacks the eSpeak data here on first use.
    espeak_cache: PathBuf,
    installs: Mutex<Installs>,
    voice: Slot,
    /// A worker of its own, so that words are timed while the voice goes on.
    aligner: Slot,
}

#[derive(Clone)]
pub(crate) struct LocalSpeech(Arc<Inner>);

/// Removes a folder on the way out, unless it was moved into place.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |count| count.get().saturating_sub(1))
        .clamp(1, 8)
}

fn total_size<'a>(files: impl IntoIterator<Item = &'a &'static ModelFile>) -> u64 {
    files.into_iter().map(|file| file.size).sum()
}

async fn remove_folder(folder: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(folder).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

impl Inner {
    fn installs(&self) -> MutexGuard<'_, Installs> {
        self.installs.lock().expect("voice installs")
    }

    fn is_runtime_ready(&self) -> bool {
        self.runtime.as_ref().is_ok_and(|runtime| {
            self.runtime_directory.join(COMPLETE).exists()
                && self.runtime_directory.join(&runtime.library).exists()
        })
    }

    fn missing(&self, files: &[&'static ModelFile]) -> Vec<&'static ModelFile> {
        files
            .iter()
            .copied()
            .filter(|file| !self.store.is_ready(file))
            .collect()
    }

    /// `linked` is the file whose outside source an installed model reports.
    fn install_of(
        &self,
        model: &str,
        files: &[&'static ModelFile],
        linked: Option<&ModelFile>,
    ) -> Value {
        let running = {
            let installs = self.installs();
            let transfer = installs.transfer.as_ref();
            transfer
                .filter(|transfer| transfer.model == model)
                .map(|transfer| transfer.progress.clone())
        };
        if let Some(progress) = running {
            let read = |value: &AtomicU64| value.load(Ordering::Relaxed);
            let is_verifying = progress.verifying.load(Ordering::Relaxed);
            return json!({
                "state": if is_verifying { "verifying" } else { "downloading" },
                "size": read(&progress.size),
                "downloaded": read(&progress.runtime) + read(&progress.model),
            });
        }
        let ready = self.is_runtime_ready();
        let missing = self.missing(files);
        if ready && missing.is_empty() {
            let mut install = json!({ "state": "installed", "size": total_size(files) });
            let origin = linked.and_then(|file| self.store.linked_from(file));
            if let Some(origin) = origin.filter(|origin| !origin.is_empty()) {
                install["linkedFrom"] = json!(origin);
            }
            return install;
        }
        let runtime = match &self.runtime {
            Ok(runtime) if !ready => runtime.size,
            _ => 0,
        };
        json!({ "state": "downloadable", "size": total_size(&missing) + runtime })
    }

    /// The system's tar reads both archive formats: `.tar.gz`, and `.zip` on Windows.
    async fn unpack(&self, library: &str, archive: &Path) -> Result<(), InstallError> {
        let folder = &self.runtime_directory;
        let mut staging = folder.as_os_str().to_owned();
        staging.push(format!(".{}.part", uuid::Uuid::new_v4()));
        let staging = Staging(PathBuf::from(staging));
        tokio::fs::create_dir_all(&staging.0)
            .await
            .map_err(failed)?;
        let status = tokio::process::Command::new("tar")
            .arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(&staging.0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .status()
            .await
            .map_err(failed)?;
        if !status.success() || !staging.0.join(library).exists() {
            return Err(failed(format!(
                "tar ended with {status} or the archive has no library."
            )));
        }
        tokio::fs::write(staging.0.join(COMPLETE), catalog::runtime_version())
            .await
            .map_err(failed)?;
        remove_folder(folder).await.map_err(failed)?;
        tokio::fs::rename(&staging.0, folder)
            .await
            .map_err(failed)?;
        // Libraries of earlier releases for this platform; nothing loads them again.
        let (platform, architecture) = super::catalog::platform();
        let suffix = format!("-{platform}-{architecture}");
        let parent = folder.parent().unwrap_or(folder);
        for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if entry.path() != *folder && name.starts_with("audio-cpp-") && name.ends_with(&suffix)
            {
                let _ = remove_folder(&entry.path()).await;
            }
        }
        Ok(())
    }

    async fn install(
        &self,
        runtime: &Runtime,
        files: Vec<&'static ModelFile>,
        progress: &Arc<TransferProgress>,
    ) -> Result<(), InstallError> {
        // Read after the install is known: no removal or link can start while it is.
        let needs_runtime = !self.is_runtime_ready();
        let missing = self.missing(&files);
        let runtime_size = if needs_runtime { runtime.size } else { 0 };
        progress
            .size
            .store(runtime_size + total_size(&missing), Ordering::Relaxed);
        let report = |count: fn(&TransferProgress) -> &AtomicU64, base: Option<u64>| {
            let progress = progress.clone();
            let report: OnProgress = Arc::new(move |step| match step {
                Progress::Downloaded(bytes) => {
                    if let Some(base) = base {
                        count(&progress).store(base + bytes, Ordering::Relaxed);
                    }
                    progress.verifying.store(false, Ordering::Relaxed);
                }
                Progress::Verifying => progress.verifying.store(true, Ordering::Relaxed),
            });
            report
        };
        if needs_runtime {
            let file = runtime.file();
            let archive = self
                .store
                .download(&file, report(|progress| &progress.runtime, Some(0)))
                .await
                .map_err(failed)?;
            self.unpack(&runtime.library, &archive).await?;
            let _ = self.store.remove(&file).await;
            progress.runtime.store(runtime.size, Ordering::Relaxed);
        }
        progress.verifying.store(false, Ordering::Relaxed);
        // Files already in place still go through the download, which verifies them.
        let mut finished = 0;
        for file in files {
            let is_counted = missing.contains(&file);
            let report = report(|progress| &progress.model, is_counted.then_some(finished));
            self.store.download(file, report).await.map_err(failed)?;
            if is_counted {
                finished += file.size;
            }
        }
        Ok(())
    }

    /// Removes the library once no installed voice and no word timing needs it.
    async fn remove_unused_runtime(&self) -> Result<(), InstallError> {
        let is_used = catalog::models()
            .iter()
            .map(|model| &model.file)
            .chain([catalog::aligner()])
            .any(|file| self.store.is_ready(file));
        if is_used {
            return Ok(());
        }
        remove_folder(&self.runtime_directory).await.map_err(failed)
    }

    /// Starts a worker and loads a model in it.
    async fn start_worker(
        &self,
        env: Vec<(&'static str, OsString)>,
        load: &Request,
    ) -> Result<(Arc<Worker>, Vec<String>), WorkerError> {
        let worker = Arc::new(Worker::start(WorkerOptions {
            mode: "synthesis",
            env,
        })?);
        {
            let mut installs = self.installs();
            installs.workers.retain(|worker| worker.strong_count() > 0);
            installs.workers.push(Arc::downgrade(&worker));
            if installs.closed {
                worker.stop();
            }
        }
        let mut answer = worker.request(load.message()).await?;
        let languages = serde_json::from_value(answer.header["languages"].take());
        Ok((worker, languages.unwrap_or_default()))
    }
}

/// The claim of a removal or a link.
struct Change(Arc<Inner>);

impl Drop for Change {
    fn drop(&mut self) {
        self.0.installs().changing = false;
    }
}

/// The files that a voice is loaded from.
struct Paths {
    model: PathBuf,
    espeak: Option<PathBuf>,
}

impl LocalSpeech {
    pub fn new(state_dir: &Path, store: ModelStore) -> Self {
        let speech = state_dir.join("speech");
        let (platform, architecture) = super::catalog::platform();
        let version = catalog::runtime_version();
        Self(Arc::new(Inner {
            store,
            runtime: catalog::runtime(),
            runtime_directory: speech
                .join("runtime")
                .join(format!("audio-cpp-{version}-{platform}-{architecture}")),
            espeak_cache: speech.join("cache"),
            installs: Mutex::default(),
            voice: Slot::default(),
            aligner: Slot::default(),
        }))
    }

    /// The install of the word timing model; nothing where local models cannot run.
    pub fn word_timing(&self) -> Option<Value> {
        self.0.runtime.as_ref().ok()?;
        Some(self.0.install_of(WORD_TIMING, &[catalog::aligner()], None))
    }

    /// `SpeechSynthesisCatalog`, its fields in the order of the schema.
    pub fn catalog(&self) -> Value {
        let models: Vec<Value> = catalog::models()
            .iter()
            .map(|model| {
                let voices = model.voices();
                let mut entry = json!({
                    "id": model.id,
                    "name": model.name,
                    "description": model.description,
                    "voices": voices.iter().map(|voice| &voice.id).collect::<Vec<_>>(),
                });
                // JavaScript puts keys that are whole numbers first.
                let (mut numbers, mut names) = (Map::new(), Map::new());
                for voice in voices {
                    if let Some(name) = &voice.name {
                        let is_number = voice.id.bytes().all(|b| b.is_ascii_digit());
                        let into = if is_number { &mut numbers } else { &mut names };
                        into.insert(voice.id.clone(), json!(name));
                    }
                }
                numbers.append(&mut names);
                if !numbers.is_empty() {
                    entry["voiceNames"] = Value::Object(numbers);
                }
                entry["languages"] = json!(model.languages);
                if model.recommended {
                    entry["recommended"] = json!(true);
                }
                entry["install"] = self
                    .0
                    .install_of(&model.id, &model.files(), Some(&model.file));
                if !model.applies_speed {
                    entry["speedAppliedByProvider"] = json!(false);
                }
                entry
            })
            .collect();
        let mut answer = json!({
            "defaultModel": catalog::models()[0].id,
            "apiKeyProvider": null,
            "supportsModelSelection": true,
            "supportsVoiceSelection": true,
            "speedAppliedByProvider": true,
        });
        if let Err(error) = &self.0.runtime {
            answer["error"] = json!(error);
        }
        answer["models"] = json!(models);
        answer
    }

    /// The running install of a model, started if there is none.
    fn transfer(&self, id: &str) -> Result<watch::Receiver<Outcome>, InstallError> {
        let files = if id == WORD_TIMING {
            vec![catalog::aligner()]
        } else {
            catalog::find(id).ok_or(InstallError::NotFound)?.files()
        };
        let inner = &self.0;
        let Ok(runtime) = inner.runtime else {
            return Err(InstallError::Unsupported);
        };
        let mut installs = inner.installs();
        if let Some(transfer) = &installs.transfer {
            return if transfer.model == id && !installs.changing {
                Ok(transfer.outcome.clone())
            } else {
                Err(InstallError::Busy)
            };
        }
        if installs.changing || installs.closed {
            return Err(InstallError::Busy);
        }
        let progress = Arc::new(TransferProgress::default());
        progress.size.store(total_size(&files), Ordering::Relaxed);
        let (finished, outcome) = watch::channel(None);
        let ticket = Ticket {
            inner: inner.clone(),
            finished,
        };
        let shown = progress.clone();
        let task = tokio::spawn(async move {
            let result = ticket.inner.install(runtime, files, &shown).await;
            let finished = ticket.finished.clone();
            drop(ticket);
            finished.send_replace(Some(result));
        });
        installs.transfer = Some(Transfer {
            model: id.to_owned(),
            progress,
            abort: task.abort_handle(),
            outcome: outcome.clone(),
        });
        Ok(outcome)
    }

    /// Ends when the install does, or when somebody cancels it.
    pub async fn download(&self, id: &str) -> Result<(), InstallError> {
        let mut outcome = self.transfer(id)?;
        match outcome.wait_for(Option::is_some).await {
            Ok(outcome) => outcome.clone().unwrap_or(Ok(())),
            Err(_) => Ok(()),
        }
    }

    pub async fn cancel(&self, id: &str) {
        let running = {
            let installs = self.0.installs();
            let transfer = installs.transfer.as_ref();
            transfer
                .filter(|transfer| transfer.model == id)
                .map(|transfer| (transfer.abort.clone(), transfer.outcome.clone()))
        };
        if let Some((abort, mut outcome)) = running {
            abort.abort();
            let _ = outcome.wait_for(Option::is_some).await;
        }
    }

    fn change(&self) -> Result<Change, InstallError> {
        let mut installs = self.0.installs();
        if installs.transfer.is_some() || installs.changing {
            return Err(InstallError::Busy);
        }
        installs.changing = true;
        Ok(Change(self.0.clone()))
    }

    /// Uses model files already on this machine, from a file or a folder to search.
    pub async fn link(&self, source: &str) -> Result<(), InstallError> {
        let inner = &self.0;
        if inner.runtime.is_err() {
            return Err(InstallError::Unsupported);
        }
        let linked = {
            let _change = self.change()?;
            let files = catalog::models().iter().flat_map(LocalModel::files);
            let files = files.cloned().collect();
            inner
                .store
                .link(files, source.to_owned())
                .await
                .map_err(failed)?
        };
        // The ids of files name repositories, which several models share.
        let is_linked = |file: &ModelFile| linked.iter().any(|l| l.filename == file.filename);
        let owners = || {
            catalog::models()
                .iter()
                .filter(|model| model.files().into_iter().any(&is_linked))
        };
        let model = owners()
            .find(|model| is_linked(&model.file))
            .or_else(|| owners().next())
            .ok_or(InstallError::NotFound)?;
        if inner.is_runtime_ready() && inner.missing(&model.files()).is_empty() {
            return Ok(());
        }
        // The model file is in place; an install fetches only the library and voices it lacks.
        self.download(&model.id).await
    }

    /// Removes a model, and the shared library once nothing installed needs it.
    pub async fn remove(&self, id: &str) -> Result<(), InstallError> {
        let inner = &self.0;
        if id == WORD_TIMING {
            let _change = self.change()?;
            let mut aligner = inner.aligner.take().await;
            aligner.unload().await;
            inner
                .store
                .remove(catalog::aligner())
                .await
                .map_err(failed)?;
            return inner.remove_unused_runtime().await;
        }
        let model = catalog::find(id).ok_or(InstallError::NotFound)?;
        let _change = self.change()?;
        let mut voice = inner.voice.take().await;
        if voice
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.model == id)
        {
            voice.unload().await;
        }
        let remaining: Vec<&LocalModel> = catalog::models()
            .iter()
            .filter(|other| other.id != id && inner.store.is_ready(&other.file))
            .collect();
        // The eSpeak data and the clips stay while another installed model reads them.
        let is_shared = |file: &ModelFile| {
            remaining
                .iter()
                .any(|model| model.files().iter().any(|f| f.filename == file.filename))
        };
        for file in model.files() {
            if !is_shared(file) {
                inner.store.remove(file).await.map_err(failed)?;
            }
        }
        if model.uses_espeak && !remaining.iter().any(|model| model.uses_espeak) {
            remove_folder(&inner.espeak_cache).await.map_err(failed)?;
        }
        inner.remove_unused_runtime().await
    }

    /// The verified files of a voice, or nothing while any is missing.
    async fn paths(&self, model: &LocalModel) -> Option<Paths> {
        let inner = &self.0;
        if !inner.is_runtime_ready() {
            return None;
        }
        Some(Paths {
            model: inner.store.installed_path(&model.file).await?,
            espeak: match model.espeak_data() {
                Some(data) => Some(inner.store.installed_path(data).await?),
                None => None,
            },
        })
    }

    /// The model in the slot. A load goes on when its request is given up, so that the next one
    /// finds it.
    async fn loaded(
        &self,
        mut slot: InUse,
        model: &'static str,
        load: impl Future<Output = Result<(Arc<Worker>, Vec<String>), WorkerError>> + Send + 'static,
    ) -> Result<InUse, Reason> {
        let is_loaded = slot
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.model == model && loaded.worker.is_alive());
        if is_loaded {
            return Ok(slot);
        }
        let load = tokio::spawn(async move {
            slot.unload().await;
            match load.await {
                Ok((worker, languages)) => {
                    *slot.loaded = Some(Loaded {
                        model,
                        worker,
                        languages,
                    });
                    Ok(slot)
                }
                Err(error) => {
                    eprintln!("Local speech model failed to load. {error}");
                    Err(Reason::Unavailable)
                }
            }
        });
        load.await.unwrap_or(Err(Reason::Unavailable))
    }

    fn load(&self, model: PathBuf) -> Result<Load, Reason> {
        let runtime = self.0.runtime.as_ref().map_err(|_| Reason::Unavailable)?;
        Ok(Load {
            library: self.0.runtime_directory.join(&runtime.library),
            backend: runtime.backend.clone(),
            model,
            threads: threads(),
        })
    }

    async fn voice(&self, model: &'static LocalModel, paths: Paths) -> Result<InUse, Reason> {
        let slot = self.0.voice.take().await;
        let env = paths.espeak.map_or_else(Vec::new, |data| {
            vec![
                ("AUDIOCPP_ESPEAK_DATA", data.into_os_string()),
                (
                    "AUDIOCPP_ESPEAK_CACHE",
                    self.0.espeak_cache.clone().into_os_string(),
                ),
            ]
        });
        let load = Request::Load(self.load(paths.model)?);
        let inner = self.0.clone();
        self.loaded(slot, &model.id, async move {
            inner.start_worker(env, &load).await
        })
        .await
    }

    /// Loads an installed voice ahead of playback, so that the first reply starts sooner.
    pub async fn prepare(&self, id: &str) {
        let Some(model) = find_or_default(id) else {
            return;
        };
        if let Some(paths) = self.paths(model).await {
            let _ = self.voice(model, paths).await;
        }
    }

    /// Hands over MP3 and its samples as each sentence is spoken. Dropping the future ends the
    /// speech after the piece in progress.
    pub async fn synthesize(
        &self,
        request: &SynthesisRequest,
        mut emit: impl FnMut(Part),
    ) -> Result<(), Reason> {
        if self.0.runtime.is_err() {
            return Err(Reason::Unavailable);
        }
        let model = find_or_default(&request.model).ok_or(Reason::ModelUnavailable)?;
        let paths = self.paths(model).await;
        let voices = model.voices();
        let voice = voices
            .iter()
            .find(|voice| voice.id == request.voice)
            .unwrap_or(&voices[0]);
        let clip = voice.clip.as_ref();
        let voice_file = voice.file.as_ref().or(clip.map(|clip| &clip.file));
        let voice_path = match voice_file {
            Some(file) => {
                let path = self.0.store.installed_path(file).await;
                Some(path.ok_or(Reason::MissingModel)?)
            }
            None => None,
        };
        let slot = self
            .voice(model, paths.ok_or(Reason::MissingModel)?)
            .await?;
        let loaded = slot.loaded.as_ref().ok_or(Reason::Unavailable)?;
        let language = catalog::language(&request.language, &loaded.languages)
            .filter(|_| model.takes_language)
            .cloned();
        let lines: Vec<Line> = sentence_spans(&request.text)
            .into_iter()
            .map(|line| Line {
                text: if model.supertonic {
                    supertonic_text(&line.text)
                } else {
                    line.text
                },
                ..line
            })
            .filter(|line| !js::trim(&line.text).is_empty())
            .collect();
        let mut options: Vec<(String, String)> = model
            .options
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let mut option = |name: &str, value: String| options.push((name.to_owned(), value));
        match (clip, &voice_path) {
            (Some(clip), _) => {
                if let Some(name) = &model.clip_text {
                    option(name, clip.text.clone());
                }
            }
            (None, Some(path)) => {
                option("voice_embedding_file", path.to_string_lossy().into_owned());
            }
            (None, None) if model.voice_option => option("voice_id", voice.id.clone()),
            (None, None) => {}
        }
        if model.applies_speed {
            option("speed", js::number(request.speed).to_string());
        }
        let speak = Request::Speak(Speak {
            lines,
            language,
            options,
            clip: voice_path.filter(|_| clip.is_some()),
        });
        let (parts, mut received) = mpsc::unbounded_channel();
        // The voice stays taken until a speech that was given up has stopped.
        let speaking = tokio::spawn(async move {
            let Some(loaded) = &*slot.loaded else {
                return Ok(());
            };
            let given_up = parts.clone();
            let on_part = Box::new(move |part: Message| {
                let _ = parts.send(part);
            });
            let mut answer = std::pin::pin!(
                loaded
                    .worker
                    .request_with_parts(speak.message(), Some(on_part))
            );
            let answer = tokio::select! {
                biased;
                answer = &mut answer => answer,
                () = given_up.closed() => {
                    loaded.worker.notify(&Message::new(json!({ "kind": CANCEL })));
                    answer.await
                }
            };
            answer.map(|_| ())
        });
        let mut seconds = 0.0;
        while let Some(part) = received.recv().await {
            if part.header["type"] == "mp3" {
                emit(Part::Mp3(part.data));
                continue;
            }
            let field = |name: &str| part.header[name].as_u64().unwrap_or(0);
            let rate = field("rate") as u32;
            let pcm: Vec<i16> = part
                .data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            let length = pcm.len() as f64 / f64::from(rate);
            emit(Part::Pcm(SpokenPcm {
                pcm,
                rate,
                start_seconds: seconds,
                start: field("start") as usize,
                end: field("end") as usize,
            }));
            seconds += length;
        }
        match speaking.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                eprintln!("Local speech synthesis failed. {error}");
                Err(Reason::Unavailable)
            }
            Err(_) => Err(Reason::Unavailable),
        }
    }

    /// Times the words of a transcript in its audio, in seconds from its start.
    pub async fn align(
        &self,
        audio: Audio,
        text: String,
        language: String,
        options: Vec<(String, String)>,
    ) -> Result<Vec<(f64, f64)>, String> {
        let model = self.0.store.installed_path(catalog::aligner()).await;
        let model = model
            .filter(|_| self.0.is_runtime_ready())
            .ok_or("The word timing model is not installed.")?;
        let load = self
            .load(model)
            .map_err(|_| "Local models cannot run here.")?;
        let slot = self.0.aligner.take().await;
        let inner = self.0.clone();
        let slot = self
            .loaded(slot, WORD_TIMING, async move {
                inner
                    .start_worker(Vec::new(), &Request::LoadAligner(load))
                    .await
            })
            .await
            .map_err(|_| "The word timing model does not load.")?;
        let request = Request::Align(Align {
            rate: audio.rate,
            text,
            language,
            options,
        });
        let mut message = request.message();
        message.data = samples_to_bytes(&audio.samples);
        // Its answer is awaited to the end even when nobody wants it, before the next request.
        let aligning = tokio::spawn(async move {
            let worker = &slot.loaded.as_ref().ok_or("No model is loaded.")?.worker;
            let mut answer = worker
                .request(message)
                .await
                .map_err(|error| error.to_string())?;
            serde_json::from_value(answer.header["words"].take()).map_err(|error| error.to_string())
        });
        aligning.await.map_err(|error| error.to_string())?
    }

    /// Stops the install and every worker, and waits until they are gone.
    pub async fn close(&self) {
        let workers = {
            let mut installs = self.0.installs();
            installs.closed = true;
            if let Some(transfer) = &installs.transfer {
                transfer.abort.abort();
            }
            std::mem::take(&mut installs.workers)
        };
        let workers: Vec<_> = workers.iter().filter_map(Weak::upgrade).collect();
        for worker in &workers {
            worker.stop();
        }
        for worker in &workers {
            worker.exited().await;
        }
    }
}

/// An empty id means the default model.
fn find_or_default(id: &str) -> Option<&'static LocalModel> {
    if id.is_empty() {
        catalog::models().first()
    } else {
        catalog::find(id)
    }
}
