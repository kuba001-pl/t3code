//! `makeTraceSink` over `makeAsyncRotatingFileSink`: records appended to a size-rotated ndjson
//! file in batches.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Notify;

const FLUSH_THRESHOLD: usize = 256;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `RotatingFileSink`: `<file>.1` is the newest backup. A rotation cut off half-way is journalled
/// beside the file, so the next writer finishes or undoes it. Node uses the same names.
pub(crate) struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    max_files: u32,
    size: u64,
    needs_recovery: bool,
}

impl RotatingFile {
    pub(crate) fn open(path: PathBuf, max_bytes: u64, max_files: u32) -> std::io::Result<Self> {
        if let Some(directory) = path.parent() {
            std::fs::create_dir_all(directory)?;
        }
        let mut file = Self {
            path,
            max_bytes,
            max_files,
            size: 0,
            needs_recovery: false,
        };
        file.needs_recovery = !file.recover().unwrap_or(false);
        if !file.needs_recovery {
            file.prune()?;
        }
        file.size = file.read_size()?;
        Ok(file)
    }

    fn beside(&self, suffix: &str) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(suffix);
        PathBuf::from(name)
    }

    fn backup(&self, index: u32) -> PathBuf {
        self.beside(&format!(".{index}"))
    }

    fn staged(&self) -> PathBuf {
        self.beside(".rotating")
    }

    fn journal(&self) -> PathBuf {
        self.beside(".rotating.json")
    }

    /// Where a backup moves to; the oldest is parked until the rotation is published.
    fn target(&self, index: u32, oldest: u32) -> PathBuf {
        if index == oldest {
            self.beside(".rotating.oldest")
        } else {
            self.backup(index + 1)
        }
    }

    fn read_size(&self) -> std::io::Result<u64> {
        match std::fs::metadata(&self.path) {
            Ok(meta) => Ok(meta.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        }
    }

    /// `false` while a published rotation's leftovers cannot be cleared.
    fn settle(&self) -> std::io::Result<bool> {
        let journal = self.journal();
        if !journal.exists() {
            return Ok(true);
        }
        if !self.staged().exists() {
            return Ok(remove(&self.beside(".rotating.oldest")).is_ok() && remove(&journal).is_ok());
        }
        let plan: Value = serde_json::from_str(&std::fs::read_to_string(&journal)?)?;
        let index = |value: &Value| value.as_u64().and_then(|n| u32::try_from(n).ok());
        let (Some(oldest), Some(backups)) = (
            index(&plan["oldest"]),
            plan["backups"]
                .as_array()
                .and_then(|list| list.iter().map(index).collect::<Option<Vec<_>>>()),
        ) else {
            return Err(std::io::Error::other("unreadable rotation journal"));
        };
        // Undone in reverse: an occupied source means that move has not run, or is undone already.
        for index in backups.into_iter().rev() {
            let (source, moved) = (self.backup(index), self.target(index, oldest));
            if !source.exists() && moved.exists() {
                std::fs::rename(moved, source)?;
            }
        }
        remove(&journal)?;
        Ok(true)
    }

    fn publish(&self) -> std::io::Result<bool> {
        let mut backups = Vec::new();
        for index in (1..=self.max_files).rev() {
            let source = self.backup(index);
            if !source.exists() {
                continue;
            }
            if index == self.max_files && std::fs::symlink_metadata(&source)?.is_dir() {
                std::fs::remove_dir_all(&source)?;
                continue;
            }
            backups.push(index);
        }
        let draft = self.beside(".rotating.json.tmp");
        std::fs::write(
            &draft,
            json!({"oldest": self.max_files, "backups": backups}).to_string(),
        )?;
        std::fs::rename(&draft, self.journal())?;
        for index in backups {
            std::fs::rename(self.backup(index), self.target(index, self.max_files))?;
        }
        std::fs::rename(self.staged(), self.backup(1))?;
        self.settle()
    }

    fn restore_active(&self) -> std::io::Result<()> {
        let staged = self.staged();
        if staged.exists() && !self.path.exists() {
            std::fs::rename(staged, &self.path)?;
        }
        Ok(())
    }

    fn recover(&self) -> std::io::Result<bool> {
        if !self.settle()? {
            return Ok(false);
        }
        if !self.staged().exists() {
            return Ok(true);
        }
        remove(&self.beside(".rotating.json.tmp"))?;
        if self.path.exists() {
            return self.publish();
        }
        self.restore_active()?;
        Ok(true)
    }

    fn rotate(&self) -> std::io::Result<bool> {
        if !self.path.exists() {
            return Ok(true);
        }
        // A denied rename of the active file must leave the backups untouched.
        std::fs::rename(&self.path, self.staged())?;
        self.publish().inspect_err(|_| {
            let undone = self
                .settle()
                .and_then(|_| remove(&self.beside(".rotating.json.tmp")))
                .and_then(|()| self.restore_active());
            if let Err(error) = undone {
                eprintln!("Could not undo a trace file rotation: {error}");
            }
        })
    }

    /// Removes backups past the limit, which a lowered limit leaves behind.
    fn prune(&self) -> std::io::Result<()> {
        let (Some(directory), Some(name)) = (
            self.path.parent(),
            self.path.file_name().and_then(|name| name.to_str()),
        ) else {
            return Ok(());
        };
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let index = entry
                .file_name()
                .to_str()
                .and_then(|entry| {
                    entry
                        .strip_prefix(name)?
                        .strip_prefix('.')
                        .map(str::to_owned)
                })
                .and_then(|suffix| {
                    let index: u64 = suffix.parse().ok()?;
                    (index.to_string() == suffix).then_some(index)
                });
            if index.is_some_and(|index| index > u64::from(self.max_files)) {
                remove(&entry.path())?;
            }
        }
        Ok(())
    }

    pub(crate) fn write(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        let written = self.write_chunk(chunk);
        if written.is_err() {
            self.size = self.read_size().unwrap_or(self.size);
        }
        written
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        if self.needs_recovery {
            let recovered = self.recover()?;
            if recovered {
                self.prune()?;
            }
            self.size = self.read_size()?;
            self.needs_recovery = !recovered;
        }
        let length = chunk.len() as u64;
        if !self.needs_recovery && self.size > 0 && self.size + length > self.max_bytes {
            self.needs_recovery = true;
            self.needs_recovery = !self.rotate()?;
            self.size = 0;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?
            .write_all(chunk)?;
        self.size += length;
        Ok(())
    }
}

fn remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// WebSocket tickets and their DPoP proofs ride in URL queries and stay valid after the request.
fn redact_credentials(text: &str) -> String {
    static PARAMS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(^|[?&"\s])(wsTicket|dpop)=[^&#"\\\s]*"#).expect("valid")
    });
    PARAMS.replace_all(text, "$1$2=<redacted>").into_owned()
}

#[derive(Default)]
struct Buffer {
    records: Vec<String>,
    bytes: usize,
    dropped: usize,
}

struct Shared {
    buffer: Mutex<Buffer>,
    /// `None` when the file cannot be opened: records are dropped, as after any disk failure.
    file: Mutex<Option<RotatingFile>>,
    pushed: Notify,
    full: Notify,
    max_bytes: usize,
}

impl Shared {
    fn flush(&self) {
        let mut file = locked(&self.file);
        let records = std::mem::take(&mut *locked(&self.buffer));
        if records.records.is_empty() && records.dropped == 0 {
            return;
        }
        let mut dropped = records.dropped;
        let mut rest = &records.records[..];
        while let Some(first) = rest.first() {
            let mut chunk = first.clone();
            let mut taken = 1;
            while let Some(next) = rest.get(taken)
                && chunk.len() + next.len() <= self.max_bytes
            {
                chunk.push_str(next);
                taken += 1;
            }
            let written = file
                .as_mut()
                .is_some_and(|file| file.write(chunk.as_bytes()).is_ok());
            if !written {
                // The batch is dropped, not kept for a retry that would only grow.
                dropped += rest.len();
                break;
            }
            rest = &rest[taken..];
        }
        if dropped > 0 {
            eprintln!("Trace writer could not keep up, dropped {dropped} records");
        }
    }
}

/// Where trace records go. Cloning shares the file.
#[derive(Clone)]
pub struct TraceSink(Arc<Shared>);

impl TraceSink {
    /// Opens the file and starts its writer on the current runtime.
    pub fn start(path: PathBuf, max_bytes: u64, max_files: u32, batch_window: Duration) -> Self {
        let file = RotatingFile::open(path.clone(), max_bytes, max_files)
            .inspect_err(|error| eprintln!("Cannot write traces to {}: {error}", path.display()))
            .ok();
        let shared = Arc::new(Shared {
            buffer: Mutex::default(),
            file: Mutex::new(file),
            pushed: Notify::new(),
            full: Notify::new(),
            max_bytes: usize::try_from(max_bytes).unwrap_or(usize::MAX),
        });
        let writer = shared.clone();
        tokio::spawn(async move {
            loop {
                writer.pushed.notified().await;
                let _ = tokio::time::timeout(batch_window, writer.full.notified()).await;
                let flushing = writer.clone();
                if tokio::task::spawn_blocking(move || flushing.flush())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        Self(shared)
    }

    pub fn push(&self, record: &Value) {
        let mut text = redact_credentials(&crate::host::usage::js_json(record));
        text.push('\n');
        if text.len() > self.0.max_bytes {
            return;
        }
        let mut buffer = locked(&self.0.buffer);
        if buffer.bytes + text.len() > self.0.max_bytes.max(4 * 1024 * 1024) {
            buffer.dropped += 1;
            return;
        }
        buffer.bytes += text.len();
        buffer.records.push(text);
        match buffer.records.len() {
            1 => self.0.pushed.notify_one(),
            FLUSH_THRESHOLD => self.0.full.notify_one(),
            _ => {}
        }
    }

    /// Writes what is buffered, before the process exits.
    pub fn flush(&self) {
        self.0.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn rotation_keeps_the_newest_backups_and_finishes_one_cut_off() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("t.ndjson");
        let mut file = RotatingFile::open(path.clone(), 4, 2).unwrap();
        for chunk in ["aaaa", "bbbb", "cccc", "dddd"] {
            file.write(chunk.as_bytes()).unwrap();
        }
        assert_eq!(
            names(directory.path()),
            ["t.ndjson", "t.ndjson.1", "t.ndjson.2"]
        );
        let read = |name: &str| std::fs::read_to_string(directory.path().join(name)).unwrap();
        assert_eq!(
            (read("t.ndjson.1"), read("t.ndjson.2")),
            ("cccc".into(), "bbbb".into())
        );

        // Killed after the oldest backup was parked: the moves are undone, then the rotation runs.
        std::fs::rename(&path, file.staged()).unwrap();
        std::fs::write(file.journal(), r#"{"oldest":2,"backups":[2,1]}"#).unwrap();
        std::fs::rename(file.backup(2), file.target(2, 2)).unwrap();
        std::fs::write(&path, "eeee").unwrap();
        RotatingFile::open(path, 4, 2).unwrap();
        assert_eq!(
            names(directory.path()),
            ["t.ndjson", "t.ndjson.1", "t.ndjson.2"]
        );
        assert_eq!(
            (read("t.ndjson.1"), read("t.ndjson.2")),
            ("dddd".into(), "cccc".into())
        );
    }

    #[test]
    fn tickets_in_urls_are_not_written() {
        assert_eq!(
            redact_credentials(r#"{"url":"/ws?wsTicket=abc&x=1","m":"dpop=e.y"}"#),
            r#"{"url":"/ws?wsTicket=<redacted>&x=1","m":"dpop=<redacted>"}"#
        );
    }
}
