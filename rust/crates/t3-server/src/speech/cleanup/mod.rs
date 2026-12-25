//! The local clean-up of English transcripts (`cleanup/` in T3): a small tagger marks fillers,
//! false starts, corrections, numbers and punctuation, and fixed rules apply what it marks.

mod atoms;
mod bpe;
mod clock;
mod code;
mod config;
mod crf;
mod decode;
mod engine;
mod itn;
mod safety;
mod text;

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

pub(crate) use config::Asr;
pub(crate) use engine::Engine;

use super::libraries;
use super::worker::{Message, Worker, WorkerError, WorkerOptions};
use crate::provider::document_text::zip::Archive;

const TOKENIZER: &str = "tokenizer.json";
const RUNTIME: &str = "runtime.json";
const MODEL: &str = "cleanup_tagger_v3.int8.onnx";
const PIN: &str = ".pin";

/// Hex's cleanup tagger 3 (MIT code; weights fine-tuned from ModernBERT-base, Apache-2.0).
const ARCHIVE_URL: &str = "https://github.com/anomalyco/hex/releases/download/model-cleanup-tagger-3/HexCleanupTagger-3-onnx.zip";
const ARCHIVE_BYTES: u64 = 26_975_342;
const ARCHIVE_SHA256: &str = "e8e468e3e36b45a0c62f6aab136a49ecb0de451e43690f02bffe5303140c42ce";
/// The files of the archive with the largest unpacked size of each.
const FILES: [(&str, u64); 3] = [(TOKENIZER, 16 << 20), (RUNTIME, 1 << 20), (MODEL, 64 << 20)];
const MAX_ENTRIES: usize = 16;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const RETRY_AFTER: Duration = Duration::from_secs(600);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// A model that still loads has this long for the load and its answer.
const LOADING_BUDGET: Duration = Duration::from_secs(1);
const STALLED: Duration = Duration::from_secs(10);

type Load = Option<Result<Arc<Worker>, ()>>;

#[derive(Default)]
struct State {
    installed: bool,
    installing: Option<AbortHandle>,
    retry_at: Option<Instant>,
    /// Counts releases, so that a load which ends after one is dropped.
    generation: u64,
    loading: Option<(watch::Receiver<Load>, AbortHandle)>,
    loaded: Option<Arc<Worker>>,
    busy_since: Option<Instant>,
    closed: bool,
}

struct Inner {
    directory: PathBuf,
    state: Mutex<State>,
}

#[derive(Clone)]
pub(crate) struct Tagger(Arc<Inner>);

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("cleanup state")
    }

    fn folder(&self) -> PathBuf {
        self.directory.join("tagger-3")
    }

    fn is_installed(&self) -> bool {
        if self.state().installed {
            return true;
        }
        let folder = self.folder();
        let installed = fs::read_to_string(folder.join(PIN)).is_ok_and(|pin| pin == ARCHIVE_SHA256)
            && FILES.iter().all(|(name, _)| folder.join(name).exists());
        self.state().installed = installed;
        installed
    }

    async fn install(&self) -> Result<(), String> {
        let stage = |stage: &str, cause: &dyn std::fmt::Display| {
            format!("Speech cleanup model install failed during {stage}: {cause}")
        };
        fs::create_dir_all(&self.directory).map_err(|error| stage("download", &error))?;
        // Beside its destination, so that publishing it is one rename.
        let staging = tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(&self.directory)
            .map_err(|error| stage("download", &error))?;
        let archive = staging.path().join("bundle.zip");
        let unpacked = staging.path().join("bundle");
        tokio::time::timeout(DOWNLOAD_TIMEOUT, download(&archive))
            .await
            .map_err(|_| stage("download", &"it took too long"))?
            .map_err(|error| stage("download", &error))?;
        let folder = self.folder();
        tokio::task::spawn_blocking(move || {
            unpack(&archive, &unpacked)?;
            write_private(&unpacked.join(PIN), ARCHIVE_SHA256.as_bytes()).map_err(message)?;
            match fs::remove_dir_all(&folder) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(message(error));
                }
                _ => {}
            }
            fs::rename(&unpacked, &folder).map_err(message)?;
            drop(staging);
            Ok(())
        })
        .await
        .map_err(|error| stage("unpack", &error))?
        .map_err(|error: String| stage("unpack", &error))
    }

    fn start_install(self: &Arc<Self>) {
        let mut state = self.state();
        if state.closed || state.installing.is_some() || waits(&state) {
            return;
        }
        let inner = self.clone();
        let task = tokio::spawn(async move {
            let result = inner.install().await;
            let mut state = inner.state();
            state.installing = None;
            if let Err(error) = result {
                state.retry_at = Some(Instant::now() + RETRY_AFTER);
                eprintln!("{error}");
            }
        });
        state.installing = Some(task.abort_handle());
    }

    /// The load that is running or done, else a new one.
    fn acquire(self: &Arc<Self>) -> watch::Receiver<Load> {
        let mut state = self.state();
        if let Some((loading, _)) = &state.loading {
            return loading.clone();
        }
        let (sender, receiver) = watch::channel(None);
        let generation = state.generation;
        let inner = self.clone();
        let task = tokio::spawn(async move {
            let result = tokio::time::timeout(STARTUP_TIMEOUT, load(&inner.folder()))
                .await
                .unwrap_or_else(|_| Err(WorkerError::new("cleanup worker startup timed out")));
            let mut state = inner.state();
            if state.generation != generation {
                return;
            }
            sender.send_replace(Some(match result {
                Ok(worker) => {
                    let worker = Arc::new(worker);
                    state.loaded = Some(worker.clone());
                    Ok(worker)
                }
                Err(_) => {
                    state.loading = None;
                    state.installed = false;
                    state.retry_at = Some(Instant::now() + RETRY_AFTER);
                    Err(())
                }
            }));
        });
        state.loading = Some((receiver.clone(), task.abort_handle()));
        receiver
    }

    /// Asks a loaded worker. Nothing when it is busy, late or fails.
    async fn ask(&self, worker: &Worker, request: Message) -> Option<String> {
        {
            let mut state = self.state();
            if worker.is_busy() {
                // Stuck for so long, it is stopped, and the next dictation starts another.
                if state
                    .busy_since
                    .is_some_and(|since| since.elapsed() > STALLED)
                {
                    worker.stop();
                }
                return None;
            }
            state.busy_since = Some(Instant::now());
        }
        let reply = worker.request(request).await.ok()?;
        Some(reply.header["text"].as_str()?.to_owned())
    }

    /// Forgets the model and gives back its process, if one runs.
    fn release(&self) -> Option<Arc<Worker>> {
        let mut state = self.state();
        state.generation += 1;
        if let Some((_, task)) = state.loading.take() {
            task.abort();
        }
        let worker = state.loaded.take()?;
        worker.stop();
        Some(worker)
    }
}

fn waits(state: &State) -> bool {
    state.retry_at.is_some_and(|at| Instant::now() < at)
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    create_private(path)?.write_all(bytes)
}

fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

async fn download(path: &Path) -> Result<(), String> {
    let mut response = crate::http_client::builder()
        .build()
        .map_err(message)?
        .get(ARCHIVE_URL)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(message)?;
    let mut file = tokio::fs::File::from_std(create_private(path).map_err(message)?);
    let mut hash = Sha256::new();
    let mut received = 0;
    while let Some(chunk) = response.chunk().await.map_err(message)? {
        received += chunk.len() as u64;
        if received > ARCHIVE_BYTES {
            return Err("the archive is larger than expected".into());
        }
        hash.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .map_err(message)?;
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(message)?;
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if received == ARCHIVE_BYTES && digest == ARCHIVE_SHA256 {
        Ok(())
    } else {
        Err("the archive failed its size or SHA-256 check".into())
    }
}

/// Takes only the known files, flat or under one folder.
fn unpack(archive: &Path, destination: &Path) -> Result<(), String> {
    let refused = || "the archive is not the cleanup model".to_owned();
    let unreadable = |stop| format!("{stop:?}");
    let archive = Archive::open(fs::read(archive).map_err(message)?).map_err(unreadable)?;
    if archive.entries.len() > MAX_ENTRIES {
        return Err(refused());
    }
    fs::create_dir(destination).map_err(message)?;
    let mut found = HashSet::new();
    for entry in archive
        .entries
        .iter()
        .filter(|entry| !entry.name.ends_with('/'))
    {
        let (folder, name) = entry.name.rsplit_once('/').unwrap_or(("", &entry.name));
        let known = FILES
            .iter()
            .any(|(file, limit)| *file == name && entry.uncompressed_size <= *limit);
        if !known
            || folder.contains('/')
            || Archive::encrypted(entry)
            || !Archive::is_readable(entry)
            || !found.insert(name)
        {
            return Err(refused());
        }
        let mut file = create_private(&destination.join(name)).map_err(message)?;
        archive.copy(entry, &mut file).map_err(unreadable)?;
    }
    if found.len() != FILES.len() {
        return Err(refused());
    }
    let runtime = fs::read_to_string(destination.join(RUNTIME)).map_err(message)?;
    config::Config::parse(&runtime)?;
    Ok(())
}

async fn load(folder: &Path) -> Result<Worker, WorkerError> {
    let library = libraries::onnx_runtime()
        .ok_or_else(|| WorkerError::new("ONNX Runtime is not installed"))?;
    let worker = Worker::start(WorkerOptions {
        mode: "cleanup",
        env: Vec::new(),
    })?;
    worker
        .request(Message::new(json!({
            "kind": "load",
            "folder": folder.to_string_lossy(),
            "library": library.to_string_lossy(),
        })))
        .await?;
    Ok(worker)
}

impl Tagger {
    pub fn new(state_dir: &Path) -> Self {
        Self(Arc::new(Inner {
            directory: state_dir.join("speech").join("cleanup"),
            state: Mutex::default(),
        }))
    }

    /// Removes fillers, false starts and spoken corrections, and fixes punctuation, casing and
    /// numbers without rewriting words. Nothing when the model is not installed yet, which
    /// starts its download, does not load, or misses its deadline.
    pub async fn clean(&self, text: &str, asr: Asr, terms: &[String]) -> Option<String> {
        let inner = &self.0;
        libraries::onnx_runtime()?;
        if !inner.is_installed() {
            inner.start_install();
            return None;
        }
        let started = Instant::now();
        let warm = {
            let mut state = inner.state();
            if state
                .loaded
                .as_ref()
                .is_some_and(|worker| !worker.is_alive())
            {
                state.loaded = None;
                state.loading = None;
            }
            if state.closed || (state.loaded.is_none() && waits(&state)) {
                return None;
            }
            state.loaded.is_some()
        };
        let mut loading = inner.acquire();
        let answer = async {
            let worker = loading
                .wait_for(Option::is_some)
                .await
                .ok()?
                .clone()?
                .ok()?;
            if text.split('\n').all(|line| line.trim().is_empty()) {
                return Some(text.to_owned());
            }
            let mut request = json!({
                "kind": "clean",
                "text": text,
                "asr": asr.name(),
                "terms": terms,
            });
            if !warm {
                let left = LOADING_BUDGET.saturating_sub(started.elapsed());
                request["budgetMs"] = json!(left.as_millis() as u64);
            }
            inner.ask(&worker, Message::new(request)).await
        };
        // A load that takes longer goes on for the next dictation.
        tokio::time::timeout(LOADING_BUDGET, answer)
            .await
            .ok()
            .flatten()
    }

    /// Frees the model; the next clean-up loads it again.
    pub fn release(&self) {
        self.0.release();
    }

    /// Stops the install and the model and waits until its process is gone.
    pub async fn close(&self) {
        let installing = {
            let mut state = self.0.state();
            state.closed = true;
            state.installing.take()
        };
        if let Some(task) = installing {
            task.abort();
        }
        if let Some(worker) = self.0.release() {
            worker.exited().await;
        }
    }
}
