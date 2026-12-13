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
    pub allow_non_zero_exit: bool,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub append_truncation_marker: bool,
    pub not_found_detail: Option<String>,
    /// `GitVcsDriver.execute` runs git in the host's language (only its "stable diagnostics"
    /// calls ask for English) and without optional locks; `VcsProcess` forces `LANGUAGE=C`.
    pub host_language: bool,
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

fn classify_non_zero_exit(stderr: &str) -> &'static str {
    let normalized = stderr.to_lowercase();
    if [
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
    if [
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
    "command-failed"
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

async fn collect(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    max: usize,
    marker: &str,
) -> std::io::Result<(String, bool)> {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let room = max.saturating_sub(kept.len());
        if read > room {
            truncated = true;
        }
        kept.extend_from_slice(&buffer[..read.min(room)]);
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if truncated {
        text.push_str(marker);
    }
    Ok((text, truncated))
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
        for selector in REPOSITORY_SELECTORS {
            command.env_remove(selector);
        }
        if input.host_language {
            command.env("GIT_OPTIONAL_LOCKS", "0");
        } else {
            command.env("LANGUAGE", "C");
        }
    }
    for (key, value) in &input.env {
        command.env(key, value);
    }
    for (key, value) in server_git_config_env(&input.env) {
        command.env(key, value);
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
    let work = async move {
        let write = async move {
            if let (Some(mut pipe), Some(text)) = (stdin, stdin_text) {
                let _ = pipe.write_all(text.as_bytes()).await;
                let _ = pipe.shutdown().await;
            }
        };
        let (out, err, ()) = tokio::join!(
            collect(stdout, max, marker),
            collect(stderr, max, marker),
            write
        );
        let status = child.wait().await;
        (out, err, status)
    };
    let Ok((out, err, status)) =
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
    let (stdout, stdout_truncated) = out.map_err(|e| read_error("stdout", e))?;
    let (stderr, stderr_truncated) = err.map_err(|e| read_error("stderr", e))?;
    let status = status.map_err(|e| read_error("exitCode", e))?;
    let Some(code) = status.code() else {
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
        let kind = classify_non_zero_exit(&stderr);
        let detail = if index_locked(&stderr) && input.command == "git" {
            GIT_INDEX_LOCKED_DETAIL.to_owned()
        } else {
            match kind {
                "authentication" => "Authentication failed.".to_owned(),
                "rate-limited" => "API rate limit exceeded.".to_owned(),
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
