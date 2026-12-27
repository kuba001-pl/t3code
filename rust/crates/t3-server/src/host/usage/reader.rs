//! Walks transcript folders and parses their JSONL files line by line
//! (`usageTranscriptReader.ts`).

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use super::record::{Provider, Record, dedupe_within_file};
use super::{claude, codex, muse, pi};

#[derive(Default)]
pub struct Interner(HashMap<String, Arc<str>>);

impl Interner {
    pub fn intern(&mut self, value: &str) -> Arc<str> {
        if let Some(held) = self.0.get(value) {
            return held.clone();
        }
        let held: Arc<str> = Arc::from(value);
        self.0.insert(value.to_owned(), held.clone());
        held
    }
}

#[derive(Clone, Debug)]
pub struct TranscriptFile {
    pub path: String,
    pub size: u64,
    pub mtime_ms: f64,
}

pub struct Listing {
    pub files: Vec<TranscriptFile>,
    pub failed_paths: usize,
}

fn is_transcript(name: &str) -> bool {
    name.ends_with(".jsonl")
}

/// Transcript files under `root` changed since `since_ms`, in `readdir` order (sorted by name, as
/// libuv does) so first-seen deduplication matches Node.
pub fn list_files(root: &str, provider: Provider, since_ms: f64) -> Listing {
    let mut failed_paths = 0;
    let mut candidates = Vec::new();
    walk(Path::new(root), &mut candidates, &mut failed_paths);
    let mut files = Vec::new();
    for path in candidates {
        // Muse keeps files of other kinds beside its sessions.
        if provider == Provider::Muse && !path.ends_with("/session.jsonl") {
            continue;
        }
        match fs::metadata(&path) {
            Ok(meta) => {
                let mtime_ms = meta.mtime() as f64 * 1000.0 + meta.mtime_nsec() as f64 / 1e6;
                if meta.is_file() && mtime_ms >= since_ms {
                    files.push(TranscriptFile {
                        path,
                        size: meta.len(),
                        mtime_ms,
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => failed_paths += 1,
        }
    }
    Listing {
        files,
        failed_paths,
    }
}

fn walk(dir: &Path, found: &mut Vec<String>, failed: &mut usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        *failed += 1;
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            walk(&path, found, failed);
        } else if is_transcript(&entry.file_name().to_string_lossy())
            && let Some(path) = path.to_str()
        {
            found.push(path.to_owned());
        }
    }
}

pub struct Parsed {
    /// Newline-terminated lines' records, merged per dedupe key.
    pub records: Vec<Record>,
    /// Records of an unterminated last line, which can still change.
    pub tail_records: Vec<Record>,
    pub malformed: Vec<i64>,
}

fn carries_usage(provider: Provider, line: &str) -> bool {
    match provider {
        Provider::Claude => line.contains(claude::USAGE_MARKER),
        Provider::Codex => codex::MARKERS.iter().any(|marker| line.contains(marker)),
        Provider::Pi => pi::MARKERS.iter().any(|marker| line.contains(marker)),
        Provider::Muse => muse::MARKERS.iter().any(|marker| line.contains(marker)),
        Provider::OpenCode => false,
    }
}

/// What earlier lines of a file say about later ones.
#[derive(Clone, Default)]
struct State {
    codex: codex::State,
    pi_session: Arc<str>,
}

/// None when the file cannot be read; caching that as empty would hide its usage.
pub fn parse_file(path: &str, provider: Provider) -> Option<Parsed> {
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut strings = Interner::default();
    let mut state = State::default();
    let mut records = Vec::new();
    let mut buffer = Vec::new();
    let mut tail_line: Option<Vec<u8>> = None;
    loop {
        buffer.clear();
        let read = reader.read_until(b'\n', &mut buffer).ok()?;
        if read == 0 {
            break;
        }
        if buffer.last() != Some(&b'\n') {
            tail_line = Some(std::mem::take(&mut buffer));
            break;
        }
        buffer.pop();
        parse_line(&buffer, provider, &mut state, &mut strings, &mut records);
    }
    let mut tail_records = Vec::new();
    let mut tail_state = state;
    if let Some(line) = tail_line {
        parse_line(
            &line,
            provider,
            &mut tail_state,
            &mut strings,
            &mut tail_records,
        );
    }
    Some(Parsed {
        records: dedupe_within_file(records),
        tail_records,
        malformed: tail_state.codex.malformed_timestamps().to_vec(),
    })
}

fn parse_line(
    bytes: &[u8],
    provider: Provider,
    state: &mut State,
    strings: &mut Interner,
    out: &mut Vec<Record>,
) {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    let text = String::from_utf8_lossy(bytes);
    if !carries_usage(provider, &text) {
        return;
    }
    match provider {
        Provider::Claude => out.extend(claude::parse_line(&text, strings)),
        Provider::Codex => out.extend(codex::parse_line(&text, &mut state.codex, strings)),
        Provider::Pi => out.extend(pi::parse_line(&text, &mut state.pi_session, strings)),
        Provider::Muse => out.extend(muse::parse_line(&text, strings)),
        Provider::OpenCode => {}
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn claude_line(id: u32, output: u32) -> String {
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"2026-08-01T10:00:00Z\",\"requestId\":\"req_{id}\",\
             \"sessionId\":\"session-1\",\"message\":{{\"id\":\"msg_{id}\",\"model\":\"claude-fable-5\",\
             \"usage\":{{\"input_tokens\":10,\"output_tokens\":{output}}}}}}}\n"
        )
    }

    fn codex_line(output: i64, seconds: u32) -> String {
        format!(
            "{{\"type\":\"event_msg\",\"timestamp\":\"2026-08-01T10:00:{seconds:02}Z\",\"payload\":\
             {{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":100,\"output_tokens\":{output}}}}}}}}}\n"
        )
    }

    #[test]
    fn lists_nested_jsonl_files_in_name_order_within_the_window() {
        let dir = tempfile::tempdir().expect("dir");
        let nested = dir.path().join("b");
        fs::create_dir(&nested).expect("nested");
        fs::write(dir.path().join("z.jsonl"), claude_line(1, 5)).expect("z");
        fs::write(dir.path().join("a.jsonl"), claude_line(2, 5)).expect("a");
        fs::write(nested.join("m.jsonl"), claude_line(3, 5)).expect("m");
        fs::write(nested.join("unrelated.zst"), "x").expect("zst");
        let listed = list_files(dir.path().to_str().expect("utf8"), Provider::Claude, 0.0);
        let names: Vec<_> = listed
            .files
            .iter()
            .map(|file| file.path.rsplit('/').next().unwrap_or("").to_owned())
            .collect();
        assert_eq!(names, ["a.jsonl", "m.jsonl", "z.jsonl"]);
        assert_eq!(listed.failed_paths, 0);
        assert!(
            list_files(dir.path().to_str().expect("utf8"), Provider::Claude, 1e15)
                .files
                .is_empty()
        );
    }

    #[test]
    fn claude_files_merge_partial_copies_and_keep_crlf_lines() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("t.jsonl");
        let mut file = fs::File::create(&path).expect("file");
        file.write_all(claude_line(1, 5).as_bytes()).expect("write");
        file.write_all(claude_line(1, 9).replace('\n', "\r\n").as_bytes())
            .expect("write");
        file.write_all(b"not json with \"usage\"\n").expect("write");
        let parsed = parse_file(path.to_str().expect("utf8"), Provider::Claude).expect("parsed");
        assert_eq!(parsed.records.len(), 1);
        assert_eq!(parsed.records[0].totals.output, 9);
        assert!(parsed.tail_records.is_empty());
    }

    #[test]
    fn codex_unterminated_tails_parse_against_copied_state() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("rollout.jsonl");
        let content = format!(
            "{}{}{}{}{}",
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-08-01T10:00:00Z\",\"payload\":{\"type\":\"session_meta\",\"id\":\"codex-session-1\"}}\n",
            "{\"type\":\"turn_context\",\"timestamp\":\"2026-08-01T10:00:01Z\",\"payload\":{\"type\":\"turn_context\",\"model\":\"gpt-6-astra\"}}\n",
            codex_line(9, 5),
            codex_line(13, 6).replace("\"output_tokens\":13", "\"output_tokens\":\"invalid\""),
            codex_line(21, 8).trim_end(),
        );
        fs::write(&path, content).expect("write");
        let parsed = parse_file(path.to_str().expect("utf8"), Provider::Codex).expect("parsed");
        assert_eq!(parsed.records.len(), 1);
        assert_eq!(parsed.records[0].totals.output, 9);
        assert_eq!(parsed.tail_records.len(), 1);
        assert_eq!(parsed.tail_records[0].totals.output, 21);
        assert_eq!(parsed.malformed.len(), 1);
    }

    #[test]
    fn unreadable_files_are_not_empty_transcripts() {
        assert!(parse_file("/nonexistent/x.jsonl", Provider::Claude).is_none());
    }
}
