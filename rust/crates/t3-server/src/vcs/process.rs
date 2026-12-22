//! `VcsProcess.run` (`apps/server/src/vcs/VcsProcess.ts`) over `ProcessRunner`: at most eight git
//! processes at once, inherited repository selectors unset, `LANGUAGE=C`, the server's git config
//! appended through `GIT_CONFIG_COUNT`, a timeout, and output capped by truncation.

use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_000_000;
const VCS_PROCESS_CONCURRENCY: usize = 8;
const NON_GIT_PROCESS_CONCURRENCY: usize = VCS_PROCESS_CONCURRENCY / 2;
pub const GIT_INDEX_LOCKED_DETAIL: &str =
    "Git's index is locked. Wait for other Git operations to finish, then try again.";

const SERVER_GIT_CONFIG: [(&str, &str); 3] = [
    ("safe.bareRepository", "explicit"),
    ("maintenance.auto", "false"),
    ("gc.auto", "0"),
];

const REPOSITORY_SELECTORS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

fn git_permits() -> &'static Semaphore {
    static PERMITS: OnceLock<Semaphore> = OnceLock::new();
    PERMITS.get_or_init(|| Semaphore::new(VCS_PROCESS_CONCURRENCY))
}

fn other_permits() -> &'static Semaphore {
    static PERMITS: OnceLock<Semaphore> = OnceLock::new();
    PERMITS.get_or_init(|| Semaphore::new(NON_GIT_PROCESS_CONCURRENCY))
}

#[derive(Debug, Clone, Default)]
pub struct Run<'a> {
    pub operation: &'a str,
    pub command: &'a str,
    pub args: Vec<String>,
    pub cwd: &'a str,
    pub stdin: Option<String>,
    pub env: Vec<(String, String)>,
    /// Inherited variables this git process must not see.
    pub unset_env: &'static [&'static str],
    pub allow_non_zero_exit: bool,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub append_truncation_marker: bool,
    pub not_found_detail: Option<String>,
    /// `GitVcsDriver.execute` runs git in the host's language (only its "stable diagnostics"
    /// calls ask for English) and without optional locks; `VcsProcess` forces `LANGUAGE=C`.
    pub host_language: bool,
    /// With a truncation marker: stop reading and end the process once stdout hits the cap,
    /// reporting exit 0 (`stopAtOutputLimit`).
    pub stop_at_limit: bool,
    /// Receives each stdout and stderr line (`\r\n`, `\r` or `\n` ended) as it arrives, even
    /// past the output cap (`progress` with `keepLineCallbacksAfterTruncation`).
    pub lines: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Like `lines`, for stdout alone.
    pub stdout_lines: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// The command's own reading of a failure's stderr (`classifyFailure`).
    pub classify: Option<fn(&str) -> Option<&'static str>>,
}

impl<'a> Run<'a> {
    pub fn git(operation: &'a str, cwd: &'a str, args: &[&str]) -> Self {
        Self {
            operation,
            command: "git",
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd,
            ..Self::default()
        }
    }

    pub fn allow_non_zero(mut self) -> Self {
        self.allow_non_zero_exit = true;
        self
    }

    pub fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    pub fn max_output(mut self, bytes: usize) -> Self {
        self.max_output_bytes = Some(bytes);
        self
    }

    pub fn stdin(mut self, stdin: String) -> Self {
        self.stdin = Some(stdin);
        self
    }
}

#[derive(Debug, Clone)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Bytes read up to and including the chunk that overflowed stdout's cap.
    pub stdout_overflow_length: Option<usize>,
}

/// A `VcsError` as the TS server encodes it: the tagged fields, and the message its getter
/// derives (which a `Defect` cause carries).
#[derive(Debug, Clone)]
pub struct VcsError {
    pub fields: Value,
    pub message: String,
}

impl VcsError {
    pub fn tag(&self) -> &str {
        self.fields["_tag"].as_str().unwrap_or_default()
    }

    /// The error as a nested `cause` (Effect's `Defect` encoding of an `Error`).
    pub fn as_defect(&self) -> Value {
        let mut defect = json!({"name": self.tag(), "message": self.message});
        if let Some(cause) = self.fields.get("cause") {
            defect["cause"] = cause.clone();
        }
        defect
    }

    pub fn detail(&self) -> String {
        self.fields
            .get("detail")
            .and_then(Value::as_str)
            .map_or_else(|| self.message.clone(), str::to_owned)
    }
}

fn base(run: &Run<'_>) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert("operation".into(), json!(run.operation));
    map.insert("command".into(), json!(run.command));
    map.insert("cwd".into(), json!(run.cwd));
    map.insert("argumentCount".into(), json!(run.args.len()));
    map
}

fn tagged(tag: &str, mut fields: serde_json::Map<String, Value>, message: String) -> VcsError {
    let mut ordered = serde_json::Map::new();
    ordered.insert("_tag".into(), json!(tag));
    ordered.append(&mut fields);
    VcsError {
        fields: Value::Object(ordered),
        message,
    }
}

#[cfg(test)]
fn classify_non_zero_exit(stderr: &str) -> &'static str {
    classify_with(stderr, None)
}

fn classify_with(stderr: &str, command_kind: Option<&'static str>) -> &'static str {
    let normalized = stderr.to_lowercase();
    if command_kind == Some("authentication")
        || [
            "authentication failed",
            "not logged in",
            "no oauth token",
            "unauthorized",
        ]
        .iter()
        .any(|needle| normalized.contains(needle))
    {
        return "authentication";
    }
    if command_kind == Some("rate-limited")
        || [
            "api rate limit",
            "rate limit exceeded",
            "secondary rate limit",
            "too many requests",
            "http 429",
        ]
        .iter()
        .any(|needle| normalized.contains(needle))
    {
        return "rate-limited";
    }
    command_kind.unwrap_or("command-failed")
}

fn is_transient_git_exit(stderr: &str) -> bool {
    static PATTERNS: OnceLock<[regex::Regex; 2]> = OnceLock::new();
    let [lock, missing] = PATTERNS.get_or_init(|| {
        [
            regex::Regex::new(r#"(?i)unable to create [^\n]*\.lock['"]?: file exists"#)
                .expect("valid"),
            regex::Regex::new(
                r"(?i)(?:unable to stat|lstat\(|error: open\()[^\n]+: no such file or directory",
            )
            .expect("valid"),
        ]
    });
    lock.is_match(stderr) || missing.is_match(stderr)
}

fn index_locked(stderr: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(
                r#"(?im)^fatal: unable to create ['"][^\r\n]*[/\\]index\.lock['"]: file exists\.?$"#,
            )
            .expect("valid")
        })
        .is_match(stderr)
}

/// The env entries `serverGitConfigEnv` appends after the inherited `GIT_CONFIG_COUNT` ones.
fn server_git_config_env(extra: &[(String, String)]) -> Vec<(String, String)> {
    let inherited = extra
        .iter()
        .rev()
        .find(|(key, _)| key == "GIT_CONFIG_COUNT")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("GIT_CONFIG_COUNT").ok());
    let mut count = match inherited.as_deref() {
        None | Some("") => 0usize,
        Some(value) => match value.trim_start().trim_start_matches('+').parse::<usize>() {
            Ok(count) => count,
            // Git reports an invalid count itself.
            Err(_) => return Vec::new(),
        },
    };
    let mut env = Vec::new();
    for (key, value) in SERVER_GIT_CONFIG {
        env.push((format!("GIT_CONFIG_KEY_{count}"), key.to_owned()));
        env.push((format!("GIT_CONFIG_VALUE_{count}"), value.to_owned()));
        count += 1;
    }
    env.push(("GIT_CONFIG_COUNT".into(), count.to_string()));
    env
}

struct Collected {
    text: String,
    truncated: bool,
    overflow_length: Option<usize>,
}

/// Drops an incomplete UTF-8 sequence a byte cap cut off.
fn trim_partial_utf8(bytes: &mut Vec<u8>) {
    if let Err(error) = std::str::from_utf8(bytes)
        && error.error_len().is_none()
    {
        bytes.truncate(error.valid_up_to());
    }
}

/// Splits output into lines for a line callback, keeping an unfinished line for the next chunk.
fn send_lines(
    lines: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
    pending: &mut Vec<u8>,
    chunk: &[u8],
    end: bool,
) {
    let Some(lines) = lines else {
        return;
    };
    pending.extend_from_slice(chunk);
    let mut start = 0;
    let mut index = 0;
    while index < pending.len() {
        match pending[index] {
            b'\n' => {
                let _ = lines.send(String::from_utf8_lossy(&pending[start..index]).into_owned());
                start = index + 1;
            }
            b'\r' => {
                // A `\r` closing the chunk may be half of a `\r\n`.
                if index + 1 == pending.len() && !end {
                    break;
                }
                let _ = lines.send(String::from_utf8_lossy(&pending[start..index]).into_owned());
                if pending.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    pending.drain(..start);
    if end && !pending.is_empty() {
        let _ = lines.send(String::from_utf8_lossy(pending).into_owned());
        pending.clear();
    }
}

async fn collect(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    max: usize,
    marker: &str,
    stop_at_limit: bool,
    lines: Option<&tokio::sync::mpsc::UnboundedSender<String>>,
) -> std::io::Result<Collected> {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut overflow_length = None;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut pending = Vec::new();
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            send_lines(lines, &mut pending, &[], true);
            break;
        }
        send_lines(lines, &mut pending, &buffer[..read], false);
        if truncated {
            continue;
        }
        let room = max.saturating_sub(kept.len());
        if read > room {
            truncated = true;
            overflow_length = Some(kept.len() + read);
        }
        kept.extend_from_slice(&buffer[..read.min(room)]);
        if truncated && stop_at_limit {
            break;
        }
    }
    if truncated {
        trim_partial_utf8(&mut kept);
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if truncated {
        text.push_str(marker);
    }
    Ok(Collected {
        text,
        truncated,
        overflow_length,
    })
}

/// The environment every git process gets: inherited repository selectors unset, optional
/// locks off (or English diagnostics), `env`, then the server's own config entries.
pub fn apply_git_env(command: &mut Command, env: &[(String, String)], host_language: bool) {
    for selector in REPOSITORY_SELECTORS {
        command.env_remove(selector);
    }
    if host_language {
        command.env("GIT_OPTIONAL_LOCKS", "0");
    } else {
        command.env("LANGUAGE", "C");
    }
    for (key, value) in env {
        command.env(key, value);
    }
    for (key, value) in server_git_config_env(env) {
        command.env(key, value);
    }
}

/// Runs one process with `VcsProcess` semantics.
pub async fn run(input: Run<'_>) -> Result<Output, VcsError> {
    let permits = if input.command == "git" {
        git_permits()
    } else {
        other_permits()
    };
    let _permit = permits.acquire().await.expect("semaphore never closes");
    run_unbounded(&input).await
}

async fn run_unbounded(input: &Run<'_>) -> Result<Output, VcsError> {
    let timeout_ms = input.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    let max = input.max_output_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);
    let marker = if input.append_truncation_marker {
        "\n\n[truncated]"
    } else {
        ""
    };
    let mut command = Command::new(input.command);
    command
        .args(&input.args)
        .current_dir(Path::new(input.cwd))
        .stdin(if input.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if input.command == "git" {
        apply_git_env(&mut command, &input.env, input.host_language);
        for name in input.unset_env {
            command.env_remove(name);
        }
    } else {
        for (key, value) in &input.env {
            command.env(key, value);
        }
        for (key, value) in server_git_config_env(&input.env) {
            command.env(key, value);
        }
    }
    let mut child = command.spawn().map_err(|error| {
        let mut fields = base(input);
        fields.insert(
            "cause".into(),
            crate::workspace::wire::io_defect(&error, "spawn", input.command),
        );
        tagged(
            "VcsProcessSpawnError",
            fields,
            format!(
                "VCS process failed to spawn in {}: {} ({})",
                input.operation, input.command, input.cwd
            ),
        )
    })?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let stdin_text = input.stdin.clone();
    let stop_at_limit = input.stop_at_limit && input.append_truncation_marker;
    let pid = child.id();
    let work = async move {
        let write = async move {
            if let (Some(mut pipe), Some(text)) = (stdin, stdin_text) {
                let _ = pipe.write_all(text.as_bytes()).await;
                let _ = pipe.shutdown().await;
            }
        };
        let read_stdout = async {
            let lines = input.lines.as_ref().or(input.stdout_lines.as_ref());
            let out = collect(stdout, max, marker, stop_at_limit, lines).await;
            // SIGTERM lets git remove its lock files; it reads no further than the cap.
            if out.as_ref().is_ok_and(|o| o.truncated && stop_at_limit)
                && let Some(pid) = pid.and_then(|p| rustix::process::Pid::from_raw(p as i32))
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            }
            out
        };
        let read_stderr = collect(stderr, max, marker, false, input.lines.as_ref());
        let (out, err, ()) = tokio::join!(read_stdout, read_stderr, write);
        let stopped = out.as_ref().is_ok_and(|o| o.truncated && stop_at_limit);
        let status = child.wait().await;
        (out, err, status, stopped)
    };
    let Ok((out, err, status, stopped)) =
        tokio::time::timeout(Duration::from_millis(timeout_ms), work).await
    else {
        let mut fields = base(input);
        fields.insert("timeoutMs".into(), json!(timeout_ms));
        return Err(tagged(
            "VcsProcessTimeoutError",
            fields,
            format!(
                "VCS process timed out in {}: {} ({}) after {timeout_ms}ms",
                input.operation, input.command, input.cwd
            ),
        ));
    };
    let read_error = |stream: &str, error: std::io::Error| {
        let mut fields = base(input);
        fields.insert("stream".into(), json!(stream));
        fields.insert(
            "cause".into(),
            json!({"name": "Error", "message": error.to_string()}),
        );
        tagged(
            "VcsProcessOutputReadError",
            fields,
            format!(
                "VCS process failed to read {stream} in {}: {} ({})",
                input.operation, input.command, input.cwd
            ),
        )
    };
    let out = out.map_err(|e| read_error("stdout", e))?;
    let err = err.map_err(|e| read_error("stderr", e))?;
    let (stdout, stdout_truncated, stdout_overflow_length) =
        (out.text, out.truncated, out.overflow_length);
    let (stderr, stderr_truncated) = (err.text, err.truncated);
    let status = status.map_err(|e| read_error("exitCode", e))?;
    // Stopping fails with a signal; TS reports exit 0 for a process it stopped at the cap.
    let code = if stopped { Some(0) } else { status.code() };
    let Some(code) = code else {
        return Err(tagged(
            "VcsProcessMissingExitCodeError",
            base(input),
            format!(
                "VCS process completed without an exit code in {}: {} ({})",
                input.operation, input.command, input.cwd
            ),
        ));
    };
    if !input.allow_non_zero_exit && code != 0 {
        let kind = classify_with(
            &stderr,
            input.classify.and_then(|classify| classify(&stderr)),
        );
        let detail = if index_locked(&stderr) && input.command == "git" {
            GIT_INDEX_LOCKED_DETAIL.to_owned()
        } else {
            match kind {
                "authentication" => "Authentication failed.".to_owned(),
                "rate-limited" => "API rate limit exceeded.".to_owned(),
                "not-found" => input
                    .not_found_detail
                    .clone()
                    .unwrap_or_else(|| "VCS resource not found.".to_owned()),
                _ => "Process exited with a non-zero status.".to_owned(),
            }
        };
        let mut fields = base(input);
        fields.insert("exitCode".into(), json!(code));
        fields.insert("detail".into(), json!(detail));
        fields.insert("failureKind".into(), json!(kind));
        if input.command == "git" && kind == "command-failed" && is_transient_git_exit(&stderr) {
            fields.insert("retryable".into(), json!(true));
        }
        fields.insert("stderrLength".into(), json!(stderr.encode_utf16().count()));
        fields.insert("stderrTruncated".into(), json!(stderr_truncated));
        let message = format!(
            "VCS process failed in {}: {} ({}) exited with {code} - {detail}",
            input.operation, input.command, input.cwd
        );
        return Err(tagged("VcsProcessExitError", fields, message));
    }
    Ok(Output {
        exit_code: code,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        stdout_overflow_length,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_server_config_after_inherited_entries() {
        let env = server_git_config_env(&[("GIT_CONFIG_COUNT".into(), "2".into())]);
        assert_eq!(
            env[0],
            ("GIT_CONFIG_KEY_2".into(), "safe.bareRepository".into())
        );
        assert_eq!(
            env.last().unwrap(),
            &("GIT_CONFIG_COUNT".into(), "5".into())
        );
        assert!(server_git_config_env(&[("GIT_CONFIG_COUNT".into(), "x".into())]).is_empty());
    }

    #[test]
    fn classifies_failures_like_ts() {
        assert_eq!(
            classify_non_zero_exit("fatal: Authentication failed"),
            "authentication"
        );
        assert_eq!(classify_non_zero_exit("HTTP 429"), "rate-limited");
        assert_eq!(classify_non_zero_exit("fatal: nope"), "command-failed");
        assert!(index_locked(
            "fatal: Unable to create '/r/.git/index.lock': File exists."
        ));
    }
}
