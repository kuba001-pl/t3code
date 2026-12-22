//! `ClaudeTaskOutputTail`: Claude withholds a command's stdout until its tool result, so the live
//! output comes from the file its task writes. The private layout can change; a missing file only
//! means no live output.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::oneshot;

const POLL: Duration = Duration::from_millis(250);
/// Bounds discovery when Claude never writes the file.
const MAX_LOCATE_ATTEMPTS: usize = 40;
/// Skips ahead of fast writers; only the tail is displayed.
const MAX_READ_BYTES: u64 = 256 * 1024;

/// `claudeTaskOutputRoot`: Claude Code's per-user temp root, seen from the CLI's environment.
pub(super) fn output_root(env: &[(String, String)], cwd: &str) -> PathBuf {
    let value = |name: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
            .filter(|value| !value.is_empty())
    };
    // Claude Code's macOS build ignores the TMPDIR launchd always sets.
    let fallback = if cfg!(target_os = "macos") {
        None
    } else {
        ["TMPDIR", "TMP", "TEMP"].into_iter().find_map(value)
    };
    let base = value("CLAUDE_CODE_TMPDIR")
        .map(|base| base.trim().to_owned())
        .filter(|base| !base.is_empty())
        .or(fallback)
        .unwrap_or_else(|| "/tmp".to_owned());
    Path::new(cwd)
        .join(base)
        .join(format!("claude-{}", rustix::process::getuid().as_raw()))
}

fn locate(root: &Path, session_id: &str, task_id: &str) -> Option<PathBuf> {
    std::fs::read_dir(root).ok()?.flatten().find_map(|project| {
        let file = project
            .path()
            .join(session_id)
            .join("tasks")
            .join(format!("{task_id}.output"));
        file.exists().then_some(file)
    })
}

/// Reads a growing file as text, keeping a code point split between two reads for the next one.
#[derive(Default)]
struct Reader {
    offset: u64,
    partial: Vec<u8>,
}

impl Reader {
    /// The text written since the last read; output skipped to catch up reads as a line break.
    fn read(&mut self, file: &Path) -> String {
        let size = std::fs::metadata(file).map_or(self.offset, |info| info.len());
        if size < self.offset {
            *self = Self::default();
        }
        if size == self.offset {
            return String::new();
        }
        let start = self.offset.max(size.saturating_sub(MAX_READ_BYTES));
        let mut bytes = Vec::new();
        let read = std::fs::File::open(file).and_then(|mut handle| {
            handle.seek(SeekFrom::Start(start))?;
            handle.take(size - start).read_to_end(&mut bytes)
        });
        if read.is_err() {
            return String::new();
        }
        let mut text = String::new();
        let mut fresh = bytes.as_slice();
        if start > self.offset {
            self.partial.clear();
            text.push('\n');
            // The cut may have landed inside a code point.
            let inside = fresh
                .iter()
                .take_while(|byte| **byte & 0xc0 == 0x80)
                .count();
            fresh = &fresh[inside..];
        }
        self.offset = start + bytes.len() as u64;
        self.partial.extend_from_slice(fresh);
        let mut rest = self.partial.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, invalid) = rest.split_at(error.valid_up_to());
                    text.push_str(&String::from_utf8_lossy(valid));
                    let Some(length) = error.error_len() else {
                        rest = invalid;
                        break;
                    };
                    text.push(char::REPLACEMENT_CHARACTER);
                    rest = &invalid[length..];
                }
            }
        }
        self.partial = rest.to_vec();
        text
    }
}

async fn tail(
    root: PathBuf,
    session_id: String,
    task_id: String,
    mut stop: oneshot::Receiver<()>,
    on_chunk: impl Fn(&str),
) {
    let mut attempts = 1;
    let file = loop {
        if let Some(file) = locate(&root, &session_id, &task_id) {
            break file;
        }
        if attempts == MAX_LOCATE_ATTEMPTS || tokio::time::timeout(POLL, &mut stop).await.is_ok() {
            return;
        }
        attempts += 1;
    };
    let mut stopped = !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    let mut reader = Reader::default();
    loop {
        let text = reader.read(&file);
        if !text.is_empty() {
            on_chunk(&text);
        }
        if stopped {
            if !reader.partial.is_empty() {
                on_chunk("\u{fffd}");
            }
            return;
        }
        stopped = tokio::time::timeout(POLL, &mut stop).await.is_ok();
    }
}

struct Tail {
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

/// `taskOutputTails`: the tails of a session's running commands, by tool call. Dropping one ends
/// it after a last read.
#[derive(Default)]
pub(super) struct Tails(HashMap<String, Tail>);

impl Tails {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn has(&self, tool_use_id: &str) -> bool {
        self.0.contains_key(tool_use_id)
    }

    pub(super) fn start(
        &mut self,
        tool_use_id: &str,
        root: PathBuf,
        session_id: &str,
        task_id: &str,
        on_chunk: impl Fn(&str) + Send + 'static,
    ) {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(tail(
            root,
            session_id.to_owned(),
            task_id.to_owned(),
            stopped,
            on_chunk,
        ));
        self.0.insert(tool_use_id.to_owned(), Tail { stop, task });
    }

    /// The tails of the calls `ends` selects, to be finished with [`finish`].
    pub(super) fn take(&mut self, ends: impl Fn(&str) -> bool) -> Ending {
        Ending(
            self.0
                .extract_if(|id, _| ends(id))
                .map(|(_, tail)| tail)
                .collect(),
        )
    }
}

pub(super) struct Ending(Vec<Tail>);

impl Ending {
    /// Waits for each tail's last read, so its output lands before the call settles.
    pub(super) async fn finish(self) {
        for Tail { stop, task } in self.0 {
            let _ = stop.send(());
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_joins_split_code_points_and_marks_skipped_output() {
        let dir = std::env::temp_dir().join(format!("t3-tail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.output");
        let bytes = "a\u{e9}b".as_bytes();
        let mut reader = Reader::default();
        std::fs::write(&file, &bytes[..2]).unwrap();
        assert_eq!(reader.read(&file), "a");
        std::fs::write(&file, bytes).unwrap();
        assert_eq!(reader.read(&file), "\u{e9}b");
        assert_eq!(reader.read(&file), "");

        let long = "\u{e9}".repeat(200 * 1024);
        std::fs::write(&file, format!("a\u{e9}b{long}x")).unwrap();
        let text = reader.read(&file);
        assert!(text.starts_with("\n\u{e9}") && text.ends_with("\u{e9}x"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
