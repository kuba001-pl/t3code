//! Document attachments as text (`DocumentText.ts` + `documentTextWorker.ts`): Word, Excel,
//! PowerPoint, OpenDocument, RTF, EPUB and Jupyter files get a `<file>.txt` sidecar the agent
//! reads instead of the binary.

mod document;
mod entities;
mod extract;
mod notebook;
mod rtf;
mod sax;
mod styles;
mod text;
mod tree;
mod widths;
pub(crate) mod zip;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const MAX_INPUT: u64 = 16 * 1024 * 1024;
pub const MAX_OUTPUT: usize = 1_000_000;
const EXTENSIONS: &[&str] = &[
    "docx", "xlsx", "pptx", "odt", "ods", "odp", "rtf", "epub", "ipynb",
];

/// Why extraction stopped: a limit (the text so far is kept), a document the worker rejects
/// (Node's exit 2), or a failure to read it that a retry may not repeat.
#[derive(Debug)]
pub enum Stop {
    Truncation(&'static str),
    Fail(String),
    Io(String),
}

/// What a document yields, in reading order (`TextPart`).
#[derive(Debug, Clone)]
pub enum Part {
    Text(String),
    CellStart,
    CellEnd,
    LineStart,
    ThematicBreak,
    RtfNoteStart,
    RtfNoteEnd,
    RtfNestedCellEnd,
    ColumnGap(usize),
    ImageDescription(String),
    Fallback(String),
    NotebookCell {
        heading: String,
        source: Vec<String>,
        outputs: Vec<String>,
    },
}

/// Where parts go as they are produced, so a full budget stops the walk as a generator would.
pub trait Sink {
    fn put(&mut self, part: Part) -> Result<(), Stop>;
}

impl Sink for Vec<Part> {
    fn put(&mut self, part: Part) -> Result<(), Stop> {
        self.push(part);
        Ok(())
    }
}

/// `extractDocumentText(path, extension)`.
pub fn extract(path: &Path, extension: &str) -> Result<String, Stop> {
    let mut consumer = extract::Consumer::new(extension);
    let truncated = match document::document(path, extension, &mut consumer) {
        Ok(()) => false,
        Err(Stop::Truncation(_)) => true,
        Err(error) => return Err(error),
    };
    consumer.finish(truncated)
}

fn extension_of(path: &Path) -> Option<String> {
    let name = path.to_str()?;
    let extension = name.rsplit('.').next()?.to_lowercase();
    (name.contains('.') && EXTENSIONS.contains(&extension.as_str())).then_some(extension)
}

fn sidecar(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".txt");
    PathBuf::from(name)
}

/// `resolveExtractedTextPath`: the sidecar of a supported document, when it exists.
pub fn extracted_text_path(path: &Path) -> Option<PathBuf> {
    extension_of(path)?;
    let sidecar = sidecar(path);
    sidecar.exists().then_some(sidecar)
}

struct Service {
    /// A large document peaks near 270 MiB in Node's worker; two at a time bound memory.
    slots: tokio::sync::Semaphore,
    /// Paths that failed: retry after the instant, or never.
    failed: Mutex<Vec<(PathBuf, Option<Instant>)>>,
    in_flight: Mutex<HashMap<PathBuf, Arc<tokio::sync::OnceCell<Option<PathBuf>>>>>,
    attempt: std::sync::atomic::AtomicU64,
}

static SERVICE: LazyLock<Service> = LazyLock::new(|| Service {
    slots: tokio::sync::Semaphore::new(2),
    failed: Mutex::new(Vec::new()),
    in_flight: Mutex::new(HashMap::new()),
    attempt: std::sync::atomic::AtomicU64::new(0),
});

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn run_extraction(path: PathBuf) -> Option<PathBuf> {
    let service = &*SERVICE;
    let _slot = service.slots.acquire().await.ok()?;
    let sidecar = sidecar(&path);
    if sidecar.exists() {
        return Some(sidecar);
    }
    let blocked = lock(&service.failed)
        .iter()
        .find(|(failed, _)| *failed == path)
        .map(|(_, until)| until.is_none_or(|until| until > Instant::now()));
    if blocked == Some(true) {
        return None;
    }
    let size = std::fs::metadata(&path).ok()?.len();
    if size > MAX_INPUT {
        return None;
    }
    let extension = format!(".{}", extension_of(&path)?);
    let source = path.clone();
    let work = tokio::task::spawn_blocking(move || extract(&source, &extension));
    let outcome = match tokio::time::timeout(Duration::from_secs(15), work).await {
        Ok(Ok(Ok(text))) => Ok(text),
        Ok(Ok(Err(Stop::Fail(_) | Stop::Truncation(_)))) => Err(None),
        _ => Err(Some(Instant::now() + Duration::from_secs(1))),
    };
    let text = match outcome {
        Ok(text) => text,
        Err(until) => {
            let mut failed = lock(&service.failed);
            failed.retain(|(failed, _)| *failed != path);
            if failed.len() >= 1024 {
                failed.remove(0);
            }
            failed.push((path.clone(), until));
            eprintln!("Document text extraction failed.");
            return None;
        }
    };
    let attempt = service
        .attempt
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut pending = sidecar.as_os_str().to_owned();
    pending.push(format!(".{attempt}.part"));
    let pending = PathBuf::from(pending);
    let written = std::fs::write(&pending, text.as_bytes())
        .and_then(|()| std::fs::rename(&pending, &sidecar));
    let _ = std::fs::remove_file(&pending);
    written.ok().map(|()| sidecar)
}

/// `DocumentText.ensure`: the sidecar for a supported document, extracting it first if needed.
pub async fn ensure(path: &Path) -> Option<PathBuf> {
    extension_of(path)?;
    let sidecar = sidecar(path);
    if sidecar.exists() {
        return Some(sidecar);
    }
    let cell = lock(&SERVICE.in_flight)
        .entry(path.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
        .clone();
    let result = cell
        .get_or_init(|| run_extraction(path.to_owned()))
        .await
        .clone();
    lock(&SERVICE.in_flight).remove(path);
    result
}

#[cfg(test)]
mod tests;
