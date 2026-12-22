//! Provider failures as T3 shows them (`provider-core/src/server/failure.ts`): bounded text with
//! credentials removed.

use std::sync::LazyLock;

use fancy_regex::{Captures, Regex};
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

const MAX_MESSAGE: usize = 4_096;
const MAX_CODE: usize = 128;
const DEFAULT_MESSAGE: &str = "Provider turn failed.";
const REQUEST_TOO_LARGE: &str = "This thread's request is too large for the provider (HTTP 413), so retrying fails the same way. Start a fresh session with /clear, or continue in a new thread.";

/// ACP's reserved `auth_required` (-32000); the agent's own text is not shown.
pub const SIGN_IN: &str = "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn.";

/// `ProviderAdapterEventStreamError` without a reason of its own.
pub const STREAM_CLOSED: &str = "The provider event stream closed unexpectedly. Retry the turn; if it keeps failing, check the provider and server logs.";

/// `providerProcessExitGuidance`: what to do after a provider CLI exits on its own.
pub fn exit_guidance(permission_denied: bool) -> &'static str {
    if permission_denied {
        "It was denied access to a file or folder (EPERM). On macOS, allow T3 Code under System Settings > Privacy & Security > Files and Folders, or move the project out of Desktop, Documents, or Downloads, then retry the turn."
    } else {
        "Check the server logs for the provider's output, then retry the turn."
    }
}

/// macOS privacy protection (TCC) refuses a CLI the project folder with EPERM.
pub fn permission_denied(output: &str) -> bool {
    PERMISSION_DENIED.is_match(output).unwrap_or(false)
}

static PERMISSION_DENIED: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\bEPERM\b|Operation not permitted"));

/// Longest a provider retry may stay silent before the adapter fails the turn.
pub const RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(10 * 60);

fn regex(pattern: &str) -> Regex {
    #[allow(clippy::expect_used)]
    Regex::new(pattern).expect("a valid built-in pattern")
}

static TOO_LARGE_STATUS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^\s*(?:(?:API Error|Error|HTTP|status)(?:\s*:)?\s*)?413\b"));
static TOO_LARGE_REASON: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\b(?:Request Entity|Payload|Content) Too Large\b"));
static URL: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)\bhttps?://[^\s<>"']+"#));
static SCHEME: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\b(Bearer|Basic)\s+[^\s,;]+"));
static QUOTED_SECRET: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)(["'][\w-]*(?:access[_-]?token|api[_-]?key|authorization|credential|password|secret|token)["']\s*:\s*["'])[^"']*(["'])"#,
    )
});
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)((?<![\w-])[\w-]*(?:access[_-]?token|api[_-]?key|authorization|credential|password|secret|token)\b\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;]+)"#,
    )
});
static KEY: LazyLock<Regex> = LazyLock::new(|| regex(r"\bsk-[A-Za-z0-9_-]{16,}\b"));

fn redact_url(found: &Captures) -> String {
    let text = found.get(0).map_or("", |m| m.as_str());
    let candidate = text.trim_end_matches([')', ',', '.', ';', '!', '?']);
    let trailing = &text[candidate.len()..];
    match url::Url::parse(candidate) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            format!("{url}{trailing}")
        }
        Err(_) => "[REDACTED_URL]".to_owned(),
    }
}

fn redact(value: &str) -> String {
    let clean: String = value
        .chars()
        .map(|c| match c as u32 {
            0..=8 | 0x0b..=0x0c | 0x0e..=0x1f | 0x7f => ' ',
            _ => c,
        })
        .collect();
    let text = URL.replace_all(&clean, redact_url);
    let text = SCHEME.replace_all(&text, "$1 [REDACTED]");
    let text = QUOTED_SECRET.replace_all(&text, "${1}[REDACTED]${2}");
    let text = SECRET.replace_all(&text, "${1}[REDACTED]");
    KEY.replace_all(&text, "[REDACTED]").trim().to_owned()
}

fn bounded(value: &str, max: usize) -> String {
    let text = redact(value);
    if text.encode_utf16().count() <= max {
        return text;
    }
    let mut kept = String::new();
    let mut units = 0;
    for grapheme in text.graphemes(true) {
        units += grapheme.encode_utf16().count();
        if units > max - 1 {
            break;
        }
        kept.push_str(grapheme);
    }
    kept + "…"
}

#[derive(Default)]
pub struct Failure<'a> {
    pub class: Option<&'static str>,
    pub message: Option<&'a str>,
    pub code: Option<&'a str>,
    pub retryable: Option<bool>,
    pub reset_at: Option<String>,
}

impl Failure<'_> {
    /// `makeProviderFailure`.
    pub fn build(self) -> Value {
        let matches = |pattern: &Regex, text: &str| pattern.is_match(text).unwrap_or(false);
        let too_large = self.message.is_some_and(|message| {
            matches(&TOO_LARGE_STATUS, message) || matches(&TOO_LARGE_REASON, message)
        });
        let message = bounded(
            if too_large {
                REQUEST_TOO_LARGE
            } else {
                self.message.unwrap_or(DEFAULT_MESSAGE)
            },
            MAX_MESSAGE,
        );
        let code = self
            .code
            .map(|code| bounded(code, MAX_CODE))
            .filter(|code| !code.is_empty());
        let class = self.class.unwrap_or("unknown");
        let mut failure = json!({
            "class": class,
            "message": if message.is_empty() { DEFAULT_MESSAGE } else { &message },
            "code": code,
            "retryable": if too_large { Some(false) } else { self.retryable },
        });
        if class == "usage_limit"
            && let Some(reset_at) = self.reset_at
        {
            failure["resetAt"] = json!(reset_at);
        }
        failure
    }
}

/// The title of a turn's single failure row (`makeProviderRetryTurnItem`).
pub fn row_title(status: &str, failure: &Value) -> &'static str {
    match status {
        "running" => "Provider retry",
        "completed" => "Provider recovered",
        "interrupted" | "cancelled" => "Provider retry stopped",
        _ if failure["class"] == "usage_limit" => "Usage limit reached",
        _ => "Provider error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_text_keeps_no_credentials() {
        let failure = Failure {
            message: Some(
                "GET https://me:pw@host.dev/v1?key=abc#x), Bearer abc.def api_key=hunter2 \"token\": \"t\" sk-abcdefghijklmnopqrstu",
            ),
            ..Failure::default()
        }
        .build();
        assert_eq!(
            failure["message"],
            "GET https://host.dev/v1), Bearer [REDACTED] api_key=[REDACTED] \"token\": \"[REDACTED]\" [REDACTED]"
        );
    }
}
