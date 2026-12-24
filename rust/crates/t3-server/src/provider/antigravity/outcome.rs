//! How an Antigravity prompt really ended (`AntigravityTurnOutcome.ts`). The agent reports an
//! upstream API failure as a chat message and `end_turn`; its session log ends that turn with an
//! error step. Only steps the prompt added are read, from the session's own unlinked database.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use fancy_regex::Regex;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};
use serde_json::Value;

use super::super::failure::Failure;
use crate::orchestration::native_child_work::records;
use crate::time::{format_iso, now_ms, parse_iso};

/// CORTEX_STEP_TYPE_ERROR_MESSAGE in the native trajectory.
const ERROR_STEP: i64 = 17;
/// CORTEX_STEP_TYPE_PLANNER_RESPONSE: the model answered within this turn.
const PLANNER_STEP: i64 = 15;
/// CORTEX_STEP_STATUS_DONE.
const DONE: i64 = 3;
/// The harness error text leads the payload; a Go stack trace follows it.
const MAX_ERROR_BYTES: i64 = 16_384;
const MAX_PLANNER_BYTES: i64 = 1024 * 1024;

macro_rules! pattern {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| {
            #[allow(clippy::expect_used)]
            Regex::new($pattern).expect("a valid built-in pattern")
        });
    };
}

// The Go harness's rendering of a Google API error. Status is a gRPC code, or an HTTP status line
// such as "502 Bad Gateway". A message stops at the next error.
pattern!(
    API_ERROR,
    r"(?s)Error (\d{3}), Message: ((?:(?!, Status: |Error \d{3}, Message: ).)+), Status: ([A-Z_]+|\d{3}[^,\n]*)"
);
// Antigravity 1.5 with a Google account writes "STATUS (code NNN): message".
pattern!(
    STATUS_ERROR,
    r"(?<![A-Z_])([A-Z_]+) \(code (\d{3})\): (\P{Cc}+)"
);
// Newer builds attach the HTTP JSON body to the error step.
pattern!(ERROR_JSON_START, r#"\{\s*"error"\s*:"#);
pattern!(QUOTA_EXHAUSTED, r#"\breason"?\s*:\s*"?QUOTA_EXHAUSTED\b"#);
// Claude rejects a saved thinking block without a valid signature. It sits in the native history,
// so every later prompt to that session fails the same way.
pattern!(
    INVALID_SIGNATURE,
    r"\bmessages\.\d+\.content\.\d+(?:\.thinking\.signature: Field required|: Invalid `signature` in `thinking` block)"
);
pattern!(
    RESET_TIMESTAMP,
    r#"\bquotaResetTimeStamp"?\s*:\s*"?([^\s\]",}]+)"#
);
pattern!(
    RESET_DELAY,
    r#"\bquotaResetDelay"?\s*:\s*"?((?:\d+(?:\.\d+)?(?:ns|us|µs|μs|ms|h|m|s))+)(?=[\s\]",}])"#
);
// google.rpc.RetryInfo, which plain rate limits carry instead of a quota reset.
pattern!(
    RETRY_DELAY,
    r#"\bretryDelay"?\s*:\s*"?((?:\d+(?:\.\d+)?(?:ns|us|µs|μs|ms|h|m|s))+)(?=[\s\]",}])"#
);
// Antigravity 1.5 may state the reset only in the message: "... Resets in 4m42s.".
pattern!(
    RESETS_IN,
    r"\bResets in ((?:\d+(?:\.\d+)?(?:ns|us|µs|μs|ms|h|m|s))+)(?!\w|\.\d)"
);
pattern!(DURATION_PART, r"(\d+(?:\.\d+)?)(ns|us|µs|μs|ms|h|m|s)");
// Transport drops are written without an HTTP status. Protobuf field tags can follow strings
// directly, so the end takes no word boundary.
pattern!(STREAM_IDLE, r"\brequest failed: stream idle timeout\b");
pattern!(
    TRANSPORT_ERROR,
    r#"\b(?:stream reading error|request failed: (?:Post|Get) "https?://[^"\n]{1,512}"): [^\n]{0,256}(?:unexpected EOF|(?<![A-Za-z0-9_])EOF|connection reset by peer|broken pipe|network is unreachable|no such host|TLS handshake timeout|i/o timeout|context deadline exceeded|connection refused|use of closed network connection)(?![A-Za-z_])"#
);
pattern!(
    VERIFICATION_URL,
    r"^https://accounts\.google\.com/(?:v3/)?signin/continue\?[^\s\p{Cc}\\#]+$"
);
const NETWORK_BANNER: &str =
    "There was a network issue connecting to the server, please try again.";

fn capture<'t>(pattern: &Regex, text: &'t str) -> Option<Vec<&'t str>> {
    let found = pattern.captures(text).ok()??;
    Some(
        (0..found.len())
            .map(|index| found.get(index).map_or("", |group| group.as_str()))
            .collect(),
    )
}

fn matches(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

/// A failure a clean stop hid.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Hidden {
    pub failure: Value,
    /// The next message starts a fresh session with the thread's context.
    pub broken: bool,
    /// The native session can carry on: the turn sends this once before it fails.
    pub resume_with: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    AsReported,
    /// The reply finished though the prompt was never answered.
    Completed,
    Failed(Hidden),
}

struct LastStep {
    kind: i64,
    payload: Vec<u8>,
    reached_model: bool,
    planner_final: bool,
}

#[derive(Clone, Debug)]
struct Baseline {
    root: PathBuf,
    /// Which file the log was before the prompt; `None` when the prompt was to create it.
    identity: Option<(u64, u64)>,
    start: i64,
    /// Where the turn's first prompt started; whether the model answered spans the whole turn.
    turn_start: i64,
}

/// Runs before the prompt; [`Watch::check`] reads what the prompt added.
#[derive(Clone, Debug)]
pub(crate) struct Watch {
    session_id: String,
    /// `None`: no proof of where the prompt started, so only the stop reason counts.
    baseline: Option<Baseline>,
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_millis(100))?;
    Ok(connection)
}

fn has_steps(connection: &Connection) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'steps')",
        [],
        |row| row.get(0),
    )
}

fn last_index(path: &Path) -> rusqlite::Result<i64> {
    let connection = open(path)?;
    if !has_steps(&connection)? {
        return Ok(-1);
    }
    let last: Option<i64> =
        connection.query_row("SELECT max(idx) FROM steps", [], |row| row.get(0))?;
    Ok(last.unwrap_or(-1))
}

fn last_step(path: &Path, baseline: &Baseline) -> rusqlite::Result<Option<LastStep>> {
    let connection = open(path)?;
    if !has_steps(&connection)? {
        return Ok(None);
    }
    let has = |column: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('steps') WHERE name = ?1)",
            [column],
            |row| row.get(0),
        )
    };
    let has_format = has("step_format")?;
    let status = if has("status")? { "status" } else { "NULL" };
    let format = if has_format { "step_format" } else { "NULL" };
    let row = connection
        .query_row(
            &format!(
                "SELECT idx, step_type, {status}, {format},
                   CAST(substr(step_payload, 1, ?1) AS BLOB)
                 FROM steps WHERE idx > ?2 ORDER BY idx DESC LIMIT 1"
            ),
            (MAX_ERROR_BYTES, baseline.start),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<Vec<u8>>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((index, kind, status, format, payload)) = row else {
        return Ok(None);
    };
    // A planner step that is done but made tool calls still expects them to run.
    let mut planner_final = kind == PLANNER_STEP && status == Some(DONE);
    if planner_final && has_format {
        let whole: Option<Vec<u8>> = connection
            .query_row(
                "SELECT step_payload FROM steps WHERE idx = ?1 AND length(step_payload) <= ?2",
                (index, MAX_PLANNER_BYTES),
                |row| row.get(0),
            )
            .optional()?;
        planner_final = format == Some(0)
            && whole.is_some_and(|step| records::planner_has_calls(&step) == Some(false));
    }
    let reached_model = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM steps WHERE idx > ?1 AND step_type = ?2)",
        (baseline.turn_start, PLANNER_STEP),
        |row| row.get(0),
    )?;
    Ok(Some(LastStep {
        kind,
        payload: payload.unwrap_or_default(),
        reached_model,
        planner_final,
    }))
}

impl Watch {
    /// `turn_start`: the check of the turn's first prompt, for a prompt that steers it.
    pub(crate) fn start(profile: &Path, session_id: &str, turn_start: Option<&Self>) -> Self {
        let valid = !session_id.is_empty()
            && session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
        let baseline = valid
            .then(|| baseline(profile, session_id, turn_start))
            .flatten();
        if valid && baseline.is_none() {
            eprintln!("antigravity: the session log could not be read before the prompt");
        }
        Self {
            session_id: session_id.to_owned(),
            baseline,
        }
    }

    /// `retired`: T3 stopped waiting for an answer. Such a check runs long after the error, so a
    /// relative delay has no anchor.
    pub(crate) fn check(&self, stop_reason: &str, retired: bool) -> Outcome {
        let step = self.baseline.as_ref().and_then(|before| {
            let database = format!("{}.db", self.session_id);
            // The same file as before the prompt, or one this prompt created, still unlinked.
            let path = records::managed_path(
                &before.root,
                &["antigravity-acp", "conversations", &database],
                true,
            )?;
            if before.identity.is_some() && identity(&path) != before.identity {
                return None;
            }
            last_step(&path, before)
                .inspect_err(|error| {
                    eprintln!("antigravity: the session log could not be read: {error}");
                })
                .ok()?
        });
        let now = (!retired).then(now_ms);
        match failure(stop_reason, step.as_ref(), now) {
            Some(hidden) => Outcome::Failed(hidden),
            None if retired && step.is_some_and(|step| step.planner_final) => Outcome::Completed,
            None => Outcome::AsReported,
        }
    }
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    let info = std::fs::symlink_metadata(path).ok()?;
    Some((info.dev(), info.ino()))
}

fn baseline(profile: &Path, session_id: &str, turn_start: Option<&Watch>) -> Option<Baseline> {
    let root = std::fs::canonicalize(profile).ok()?;
    let folder = ["antigravity-acp", "conversations"];
    records::managed_path(&root, &folder, false)?;
    let database = format!("{session_id}.db");
    let (identity, start) =
        match records::managed_path(&root, &[folder[0], folder[1], &database], true) {
            Some(path) => (identity(&path), last_index(&path).ok()?),
            None => {
                // A path that exists but fails the proof is a link or other foreign entry.
                let path = root.join(folder[0]).join(folder[1]).join(&database);
                if std::fs::symlink_metadata(path).is_ok() {
                    return None;
                }
                (None, -1)
            }
        };
    // A turn's start in an earlier copy of this log has no bearing on this one.
    let turn_start = turn_start
        .filter(|turn| turn.session_id == session_id)
        .and_then(|turn| turn.baseline.as_ref())
        .filter(|turn| {
            turn.root == root
                && turn.start <= start
                && (turn.identity.is_none() || turn.identity == identity)
        })
        .map_or(start, |turn| turn.start);
    Some(Baseline {
        root,
        identity,
        start,
        turn_start,
    })
}

/// The time a quota or rate limit ends, from the error's own fields.
fn reset_at(text: &str, now: Option<i64>) -> Option<String> {
    // A timestamp that does not parse falls back to the delay.
    if let Some(at) = capture(&RESET_TIMESTAMP, text).and_then(|found| parse_iso(found[1])) {
        return Some(format_iso(at));
    }
    let delay = [&*RESET_DELAY, &*RETRY_DELAY, &*RESETS_IN]
        .into_iter()
        .find_map(|pattern| Some(capture(pattern, text)?[1].to_owned()))?;
    let ms: f64 = DURATION_PART
        .captures_iter(&delay)
        .flatten()
        .filter_map(|part| {
            let amount: f64 = part.get(1)?.as_str().parse().ok()?;
            let unit = match part.get(2)?.as_str() {
                "ns" => 1e-6,
                "us" | "µs" | "μs" => 1e-3,
                "ms" => 1.0,
                "s" => 1_000.0,
                "m" => 60_000.0,
                _ => 3_600_000.0,
            };
            Some(amount * unit)
        })
        .sum();
    let now = now.filter(|_| ms > 0.0)?;
    Some(format_iso(now + ms as i64))
}

fn balanced_object(text: &str) -> Option<&str> {
    let (mut depth, mut in_string, mut escaped) = (0, false, false);
    for (at, byte) in text.bytes().enumerate() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[..=at]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Google wants the account verified: the link it gives for that, if any.
fn verification(text: &str) -> Option<Option<String>> {
    ERROR_JSON_START
        .find_iter(text)
        .flatten()
        .find_map(|start| {
            let response: Value =
                serde_json::from_str(balanced_object(&text[start.start()..])?).ok()?;
            let error = &response["error"];
            if error["code"] != 403 || error["status"] != "PERMISSION_DENIED" {
                return None;
            }
            let info = error["details"].as_array()?.iter().find(|detail| {
                detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
                    && detail["domain"] == "cloudcode-pa.googleapis.com"
                    && detail["reason"] == "VALIDATION_REQUIRED"
                    && (detail["metadata"].is_null() || detail["metadata"].is_object())
            })?;
            let url = info["metadata"]["validation_url"].as_str().map(str::trim);
            Some(
                url.filter(|url| url.len() <= 4_096 && matches(&VERIFICATION_URL, url))
                    .map(str::to_owned),
            )
        })
}

fn failure(stop_reason: &str, step: Option<&LastStep>, now: Option<i64>) -> Option<Hidden> {
    let error = step.filter(|step| step.kind == ERROR_STEP);
    // The agent maps only the SDK's QUOTA_EXHAUSTED stop reason to `refusal`.
    if error.is_none() && stop_reason != "refusal" {
        return None;
    }
    let text = error
        .map(|step| String::from_utf8_lossy(&step.payload).into_owned())
        .unwrap_or_default();
    let reached_model = step.is_some_and(|step| step.reached_model);
    let resumable = |failure: Failure, resumes: bool| Hidden {
        failure: failure.build(),
        broken: false,
        resume_with: resumes.then_some("continue"),
    };
    // HTTP status, message and status name.
    let api_error = capture(&API_ERROR, &text)
        .map(|found| (found[1], found[2], found[3]))
        .or_else(|| capture(&STATUS_ERROR, &text).map(|found| (found[2], found[3], found[1])));
    if stop_reason == "refusal" || matches(&QUOTA_EXHAUSTED, &text) {
        let limit = Failure {
            class: Some("usage_limit"),
            message: Some("You have reached your Antigravity quota for this period."),
            code: Some(api_error.map_or("QUOTA_EXHAUSTED", |(.., status)| status)),
            retryable: Some(true),
            reset_at: reset_at(&text, now),
        };
        return Some(resumable(limit, false));
    }
    if matches(&INVALID_SIGNATURE, &text) {
        let refused = Failure {
            class: Some("provider_error"),
            message: Some(
                "Antigravity's saved conversation can no longer be sent to the model. The next message starts a fresh Antigravity session with this thread's context.",
            ),
            code: Some("INVALID_THINKING_SIGNATURE"),
            retryable: Some(true),
            ..Default::default()
        };
        return Some(Hidden {
            broken: true,
            ..resumable(refused, false)
        });
    }
    if let Some(url) = verification(&text) {
        let mut hidden = resumable(
            Failure {
                class: Some("permission_error"),
                message: Some("Verify your Google account, then retry this turn."),
                code: Some("VALIDATION_REQUIRED"),
                retryable: Some(false),
                ..Default::default()
            },
            false,
        );
        if let Some(url) = url {
            hidden.failure["verificationUrl"] = Value::String(url);
        }
        return Some(hidden);
    }
    let Some((http_status, message, status)) = api_error else {
        let idle = matches(&STREAM_IDLE, &text);
        if !idle && !text.contains(NETWORK_BANNER) && !matches(&TRANSPORT_ERROR, &text) {
            let stopped = Failure {
                class: Some("provider_error"),
                message: Some("Antigravity stopped this turn because of an error."),
                ..Default::default()
            };
            return Some(resumable(stopped, false));
        }
        let dropped = Failure {
            class: Some("transport_error"),
            message: Some(if idle {
                "Antigravity timed out waiting for a response from the server. Retry this turn."
            } else {
                "There was a network issue connecting to Antigravity. Retry this turn."
            }),
            code: Some(if idle {
                "STREAM_IDLE_TIMEOUT"
            } else {
                "NETWORK_ERROR"
            }),
            retryable: Some(true),
            ..Default::default()
        };
        return Some(resumable(dropped, reached_model));
    };
    let rate_limited = http_status == "429" || status == "RESOURCE_EXHAUSTED";
    // A 404 before the model answered is an unknown or unentitled model; after, a transient edge
    // error.
    let transient = http_status == "404" && reached_model;
    let failed = Failure {
        class: Some(if rate_limited {
            "usage_limit"
        } else {
            "provider_error"
        }),
        message: Some(message.trim()),
        code: Some(status),
        retryable: Some(
            rate_limited || transient || http_status.parse::<u16>().is_ok_and(|code| code >= 500),
        ),
        reset_at: reset_at(&text, now),
    };
    Some(resumable(failed, transient))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden(text: &str, reached_model: bool) -> Hidden {
        let step = LastStep {
            kind: ERROR_STEP,
            payload: text.as_bytes().to_vec(),
            reached_model,
            planner_final: false,
        };
        failure("end_turn", Some(&step), Some(1_797_000_000_000)).expect("a failure")
    }

    #[test]
    fn reads_what_google_said_from_the_error_step() {
        let quota = hidden(
            "Error 429, Message: You exhausted it, Status: RESOURCE_EXHAUSTED, Details: [map[reason:QUOTA_EXHAUSTED metadata:map[quotaResetDelay:1h2m3.5s]]]",
            false,
        );
        assert_eq!(quota.failure["class"], "usage_limit");
        assert_eq!(quota.failure["resetAt"], format_iso(1_797_003_723_500));
        let status = hidden("INTERNAL (code 503): Try again\u{1}x", true);
        assert_eq!(status.failure["message"], "Try again");
        assert_eq!(status.failure["retryable"], true);
        assert_eq!(status.resume_with, None);
        // A 404 once the model answered is a passing fault, before that an unknown model.
        let gone = "Error 404, Message: Not found, Status: NOT_FOUND";
        assert_eq!(hidden(gone, true).resume_with, Some("continue"));
        assert_eq!(hidden(gone, false).failure["retryable"], false);
        let signature = hidden(
            "messages.3.content.0: Invalid `signature` in `thinking` block",
            true,
        );
        assert!(signature.broken);
        let link = "https://accounts.google.com/signin/continue?sarp=1";
        let verify = hidden(
            &format!(
                r#"x {{"error": {{"code": 403, "status": "PERMISSION_DENIED", "details": [{{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "domain": "cloudcode-pa.googleapis.com", "reason": "VALIDATION_REQUIRED", "metadata": {{"validation_url": "{link}"}}}}]}}}} y"#
            ),
            false,
        );
        assert_eq!(verify.failure["verificationUrl"], link);
        assert!(failure("end_turn", None, None).is_none());
    }
}
