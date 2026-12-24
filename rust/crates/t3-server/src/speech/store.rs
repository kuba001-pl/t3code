//! The model files of this environment: download, verify, link and remove them
//! (`SpeechModelStore.ts`). The Node server uses the same folder and the same markers.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use super::js;
use crate::config;

/// A file of a Hugging Face repository; `url` replaces that source.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct ModelFile {
    pub id: String,
    pub filename: String,
    pub revision: String,
    pub size: u64,
    pub sha256: String,
    pub url: Option<String>,
}

impl ModelFile {
    fn basename(&self) -> &str {
        self.filename.rsplit('/').next().unwrap_or(&self.filename)
    }

    fn source(&self) -> String {
        self.url.clone().unwrap_or_else(|| {
            format!(
                "https://huggingface.co/{}/resolve/{}/{}",
                self.id, self.revision, self.filename
            )
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BadDownload {
    Status(u16),
    Range,
    Size,
    Verification,
}

impl std::fmt::Display for BadDownload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(status) => write!(f, "status {status}"),
            Self::Range => f.write_str("range"),
            Self::Size => f.write_str("size"),
            Self::Verification => f.write_str("verification"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum StoreError {
    #[error("Speech model download failed: {0}.")]
    Download(BadDownload),
    #[error("{0}")]
    File(#[from] io::Error),
    #[error("{0:?}")]
    Http(#[from] reqwest::Error),
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Progress {
    Downloaded(u64),
    Verifying,
}

pub(crate) type OnProgress = Arc<dyn Fn(Progress) + Send + Sync>;

const DOWNLOAD_ATTEMPTS: u32 = 3;
const LINK_SEARCH_DEPTH: u32 = 5;
const LINK_SEARCH_ENTRIES: usize = 5_000;
/// How long Node's `fetch` waits for headers, and for each next piece of a body.
const SILENCE: Duration = Duration::from_secs(300);

static STAGED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.(?:gguf|tar\.gz|zip)\.[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\.part$")
        .expect("staged file name")
});

#[derive(Clone)]
pub(crate) struct ModelStore(Arc<Files>);

struct Files {
    directory: PathBuf,
    /// Files whose digest failed, by identity, so status polls stop calling them ready.
    corrupt: Mutex<HashMap<PathBuf, String>>,
}

/// Stops the blocking work of a request that is gone.
#[derive(Default)]
struct Cancel(Arc<AtomicBool>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn suffixed(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_if_present(file: &Path) -> io::Result<()> {
    match fs::remove_file(file) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn write_private(file: &Path, text: &str) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(file)?.write_all(text.as_bytes())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

/// What a verified file is trusted by, spelled as Node spells it.
fn identity(model: &ModelFile, info: &fs::Metadata) -> String {
    let modified = info
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |time| {
            js::round(time.as_secs() as f64 * 1000.0 + f64::from(time.subsec_nanos()) / 1_000_000.0)
        });
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt as _;
        (info.dev() as f64, info.ino() as f64)
    };
    #[cfg(not(unix))]
    let (device, inode) = (0.0, 0.0);
    format!(
        "{}:{}:{modified}:{device}:{inode}",
        model.sha256,
        info.len()
    )
}

fn expected_file(model: &ModelFile, file: &Path) -> Option<fs::Metadata> {
    fs::metadata(file)
        .ok()
        .filter(|info| info.is_file() && info.len() == model.size)
}

fn digest_matches(model: &ModelFile, file: &Path, cancelled: &AtomicBool) -> bool {
    let digest = || -> io::Result<bool> {
        let mut file = fs::File::open(file)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 1 << 20];
        while !cancelled.load(Ordering::Relaxed) {
            match file.read(&mut buffer)? {
                0 => {
                    let digest = hash.finalize();
                    return Ok(digest
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>()
                        == model.sha256);
                }
                read => hash.update(&buffer[..read]),
            }
        }
        Ok(false)
    };
    digest().unwrap_or(false)
}

fn files_under(source: PathBuf) -> Vec<(PathBuf, u64)> {
    let mut files = Vec::new();
    let mut pending = vec![(source, LINK_SEARCH_DEPTH)];
    for _ in 0..LINK_SEARCH_ENTRIES {
        let Some((entry, depth)) = pending.pop() else {
            break;
        };
        let Ok(info) = fs::metadata(&entry) else {
            continue;
        };
        if info.is_file() {
            files.push((entry, info.len()));
        } else if info.is_dir() && depth > 0 {
            // Node lists a folder in byte order.
            let mut names: Vec<_> = fs::read_dir(&entry)
                .map(|names| names.flatten().map(|name| name.file_name()).collect())
                .unwrap_or_default();
            names.sort();
            pending.extend(names.iter().map(|name| (entry.join(name), depth - 1)));
        }
    }
    files
}

impl Files {
    fn path(&self, model: &ModelFile) -> PathBuf {
        self.directory.join(model.basename())
    }

    fn is_corrupt(&self, file: &Path, marker: &str) -> bool {
        let corrupt = self.corrupt.lock().expect("corrupt files");
        corrupt.get(file).is_some_and(|known| known == marker)
    }

    /// A verified file is trusted while its size, mtime, device and inode are unchanged.
    fn verified_path(
        &self,
        model: &ModelFile,
        cancelled: &AtomicBool,
        verifying: impl FnOnce(),
    ) -> Option<PathBuf> {
        let file = self.path(model);
        let marker = identity(model, &expected_file(model, &file)?);
        if self.is_corrupt(&file, &marker) {
            return None;
        }
        let record = suffixed(&file, ".verified");
        if fs::read_to_string(&record).is_ok_and(|recorded| recorded == marker) {
            return Some(file);
        }
        verifying();
        let valid = digest_matches(model, &file, cancelled);
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        if !valid {
            let mut corrupt = self.corrupt.lock().expect("corrupt files");
            corrupt.insert(file.clone(), marker.clone());
        }
        let current = expected_file(model, &file)?;
        if !valid || identity(model, &current) != marker {
            return None;
        }
        let _ = write_private(&record, &marker);
        Some(file)
    }

    fn link(
        &self,
        models: &[ModelFile],
        source: &str,
        cancelled: &AtomicBool,
    ) -> io::Result<Vec<ModelFile>> {
        let resolve = |input: &str| {
            config::expand_home(input)
                .map(|expanded| config::absolute(&expanded))
                .map_err(io::Error::other)
        };
        let literal = resolve(source)?;
        // A pasted path often carries stray edge whitespace; a name that really has it wins.
        let trimmed = js::trim(source);
        let root = if trimmed == source || fs::metadata(&literal).is_ok() {
            literal
        } else {
            resolve(trimmed)?
        };
        fs::create_dir_all(&self.directory)?;
        let mut linked: Vec<ModelFile> = Vec::new();
        for (file, size) in files_under(root) {
            for model in models {
                if model.size != size || linked.contains(model) {
                    continue;
                }
                let final_path = self.path(model);
                // The own model folder must not get a file replaced with a link to itself.
                if fs::canonicalize(&file).ok() == fs::canonicalize(&final_path).ok()
                    || self.verified_path(model, cancelled, || {}).is_some()
                {
                    continue;
                }
                let Some(hashed) = expected_file(model, &file) else {
                    continue;
                };
                if !digest_matches(model, &file, cancelled) {
                    if cancelled.load(Ordering::Relaxed) {
                        return Ok(linked);
                    }
                    continue;
                }
                // Staged then renamed, so a failed link never removes the installed file.
                let staged = suffixed(&final_path, &format!(".{}.part", uuid::Uuid::new_v4()));
                // Windows lets only privileged accounts make symlinks.
                let hard_linked = symlink(&file, &staged).is_err();
                if hard_linked {
                    fs::hard_link(&file, &staged)?;
                }
                let marker = identity(model, &hashed);
                if expected_file(model, &staged)
                    .is_none_or(|current| identity(model, &current) != marker)
                {
                    remove_if_present(&staged)?;
                    continue;
                }
                fs::rename(&staged, &final_path)?;
                // A hard link cannot be read back, so its origin is recorded beside it.
                let origin = suffixed(&final_path, ".source");
                let _ = if hard_linked {
                    write_private(&origin, &file.to_string_lossy())
                } else {
                    remove_if_present(&origin)
                };
                let _ = write_private(&suffixed(&final_path, ".verified"), &marker);
                linked.push(model.clone());
            }
        }
        Ok(linked)
    }

    /// Where the Hugging Face cache and Handy keep these same pinned files.
    fn known_copies(model: &ModelFile) -> Vec<PathBuf> {
        let Some(home) = config::home_dir() else {
            return Vec::new();
        };
        let app_data: &[&str] = if cfg!(target_os = "macos") {
            &["Library/Application Support"]
        } else if cfg!(windows) {
            &["AppData/Roaming"]
        } else {
            &[".local/share", ".config"]
        };
        let cached = home
            .join(".cache/huggingface/hub")
            .join(format!("models--{}", model.id.replacen('/', "--", 1)))
            .join("snapshots")
            .join(&model.revision)
            .join(&model.filename);
        let handy = app_data.iter().map(|folder| {
            home.join(folder)
                .join("com.pais.handy/models")
                .join(model.basename())
        });
        std::iter::once(cached).chain(handy).collect()
    }
}

impl ModelStore {
    /// No download can be active before the store opens, so staged links are leftovers.
    pub fn open(state_dir: &Path) -> Self {
        let directory = state_dir.join("speech").join("models");
        for entry in fs::read_dir(&directory).into_iter().flatten().flatten() {
            if STAGED.is_match(&entry.file_name().to_string_lossy()) {
                let _ = fs::remove_file(entry.path());
            }
        }
        Self(Arc::new(Files {
            directory,
            corrupt: Mutex::default(),
        }))
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Files, &AtomicBool) -> T + Send + 'static,
    ) -> T {
        let files = self.0.clone();
        let cancel = Cancel::default();
        let cancelled = cancel.0.clone();
        let result = tokio::task::spawn_blocking(move || work(&files, &cancelled)).await;
        drop(cancel);
        result.expect("model file task panicked")
    }

    /// Cheap size check for status polls; never hashes the file.
    pub fn is_ready(&self, model: &ModelFile) -> bool {
        let file = self.0.path(model);
        expected_file(model, &file)
            .is_some_and(|info| !self.0.is_corrupt(&file, &identity(model, &info)))
    }

    /// The outside file a linked model points at.
    pub fn linked_from(&self, model: &ModelFile) -> Option<String> {
        let file = self.0.path(model);
        fs::read_link(&file)
            .map(|target| target.to_string_lossy().into_owned())
            .or_else(|_| fs::read_to_string(suffixed(&file, ".source")))
            .ok()
    }

    /// The installed file once its SHA-256 has been verified, hashing it on first use.
    pub async fn installed_path(&self, model: &ModelFile) -> Option<PathBuf> {
        let model = model.clone();
        self.blocking(move |files, cancelled| files.verified_path(&model, cancelled, || {}))
            .await
    }

    /// Installs catalog files already on this machine as symlinks, never copies. `source` is a
    /// file or a folder to search; returns the files it installed.
    pub async fn link(
        &self,
        models: Vec<ModelFile>,
        source: String,
    ) -> Result<Vec<ModelFile>, StoreError> {
        self.blocking(move |files, cancelled| files.link(&models, &source, cancelled))
            .await
            .map_err(StoreError::File)
    }

    /// Removes T3 Code's file or link; a linked file itself is left in place.
    pub async fn remove(&self, model: &ModelFile) -> Result<(), StoreError> {
        let file = self.0.path(model);
        self.blocking(move |_, _| {
            remove_if_present(&file)?;
            for suffix in [".verified", ".source", ".part"] {
                remove_if_present(&suffixed(&file, suffix))?;
            }
            Ok(())
        })
        .await
    }

    /// Links a copy the Hugging Face cache or Handy already holds; fetches only without one.
    pub async fn download(
        &self,
        model: &ModelFile,
        progress: OnProgress,
    ) -> Result<PathBuf, StoreError> {
        let (wanted, report) = (model.clone(), progress.clone());
        let present = self
            .blocking(move |files, cancelled| {
                fs::create_dir_all(&files.directory)?;
                let verifying = || report(Progress::Verifying);
                if let Some(path) = files.verified_path(&wanted, cancelled, verifying) {
                    return Ok(Some(path));
                }
                let models = [wanted];
                Ok::<_, io::Error>(
                    Files::known_copies(&models[0])
                        .iter()
                        .any(|copy| {
                            files
                                .link(&models, &copy.to_string_lossy(), cancelled)
                                .is_ok_and(|linked| !linked.is_empty())
                        })
                        .then(|| files.path(&models[0])),
                )
            })
            .await?;
        if let Some(path) = present {
            return Ok(path);
        }
        // A fixed name lets a later download, or one after a restart, resume the bytes received.
        let partial = suffixed(&self.0.path(model), ".part");
        let result = self.fetch_and_install(model, &partial, &progress).await;
        // Bytes that do not match the catalog are discarded; an error status keeps them.
        if let Err(StoreError::Download(reason)) = &result
            && !matches!(reason, BadDownload::Status(_))
        {
            let _ = tokio::fs::remove_file(&partial).await;
        }
        result
    }

    async fn fetch_and_install(
        &self,
        model: &ModelFile,
        partial: &Path,
        progress: &OnProgress,
    ) -> Result<PathBuf, StoreError> {
        let client = crate::http_client::builder()
            .read_timeout(SILENCE)
            .build()?;
        let received = || async {
            tokio::fs::metadata(partial)
                .await
                .map_or(0, |info| info.len())
        };
        // Transport and disk failures resume from the partial file; a bad response does not.
        // Only attempts that receive nothing count against the budget.
        let mut failures = 0;
        loop {
            let offset = received().await;
            if offset == model.size {
                break;
            }
            let fetched = fetch_into(&client, model, partial, offset, progress).await;
            if let Err(refused @ StoreError::Download(_)) = fetched {
                return Err(refused);
            }
            if matches!(fetched, Ok(downloaded) if downloaded == model.size) {
                break;
            }
            failures = if received().await > offset {
                0
            } else {
                failures + 1
            };
            if failures < DOWNLOAD_ATTEMPTS {
                continue;
            }
            fetched?;
            break;
        }
        progress(Progress::Verifying);
        let (model, partial) = (model.clone(), partial.to_owned());
        self.blocking(move |files, cancelled| {
            if expected_file(&model, &partial).is_none()
                || !digest_matches(&model, &partial, cancelled)
            {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(StoreError::File(io::ErrorKind::Interrupted.into()));
                }
                return Err(StoreError::Download(BadDownload::Verification));
            }
            let final_path = files.path(&model);
            fs::rename(&partial, &final_path)?;
            let _ = remove_if_present(&suffixed(&final_path, ".source"));
            // Renaming changes the metadata, so the final identity is what counts.
            let marker = identity(&model, &fs::metadata(&final_path)?);
            let _ = write_private(&suffixed(&final_path, ".verified"), &marker);
            Ok(final_path)
        })
        .await
    }
}

fn header<'a>(response: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

fn resumes_at(response: &reqwest::Response, offset: u64, size: u64) -> bool {
    header(response, "content-range")
        .and_then(|range| range.strip_prefix("bytes "))
        .is_some_and(|range| range == format!("{offset}-{}/{size}", size - 1))
}

async fn fetch_into(
    client: &reqwest::Client,
    model: &ModelFile,
    partial: &Path,
    offset: u64,
    progress: &OnProgress,
) -> Result<u64, StoreError> {
    let mut request = client.get(model.source());
    if offset > 0 {
        request = request.header("Range", format!("bytes={offset}-"));
    }
    let mut response = request.send().await?;
    let status = response.status().as_u16();
    let resumed = offset > 0 && status == 206;
    if !resumed && status != 200 {
        return Err(StoreError::Download(BadDownload::Status(status)));
    }
    if resumed && !resumes_at(&response, offset, model.size) {
        return Err(StoreError::Download(BadDownload::Range));
    }
    let start = if resumed { offset } else { 0 };
    if header(&response, "content-length")
        .and_then(|length| length.parse::<u64>().ok())
        .is_some_and(|length| start + length != model.size)
    {
        return Err(StoreError::Download(BadDownload::Size));
    }
    let mut downloaded = start;
    progress(Progress::Downloaded(downloaded));
    let mut options = tokio::fs::OpenOptions::new();
    options.create(true);
    if resumed {
        options.append(true);
    } else {
        options.write(true).truncate(true);
    }
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(partial).await?;
    let result = async {
        while let Some(chunk) = response.chunk().await? {
            downloaded += chunk.len() as u64;
            if downloaded > model.size {
                return Err(StoreError::Download(BadDownload::Size));
            }
            progress(Progress::Downloaded(downloaded));
            file.write_all(&chunk).await?;
        }
        Ok(downloaded)
    }
    .await;
    // What was received before a failure is what the next attempt resumes from.
    file.flush().await?;
    result
}
