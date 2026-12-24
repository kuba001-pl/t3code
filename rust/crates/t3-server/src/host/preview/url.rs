//! `normalizePreviewUrl` (`packages/shared/src/preview.ts`): what a typed address opens.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::config::{is_loopback_host, is_wildcard_host};

static PROTOCOL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z][A-Za-z\d+.-]*):").expect("valid pattern"));
static LOOPBACK_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:localhost|127\.0\.0\.1|0\.0\.0\.0|\[::1?\])(?::|/|$)")
        .expect("valid pattern")
});
static WITH_AUTHORITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z][a-z\d+.-]*://|https?:/)").expect("valid pattern"));
static BARE_HOST_PORT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^/?#:@]+:[0-9]+(?:[/?#]|$)").expect("valid pattern"));

const NON_WEB_SCHEMES: &[&str] = &[
    "about:",
    "blob:",
    "chrome:",
    "data:",
    "file:",
    "ftp:",
    "javascript:",
    "mailto:",
    "sms:",
    "ssh:",
    "tel:",
    "view-source:",
    "ws:",
    "wss:",
];

pub struct InvalidUrl {
    input_length: usize,
    reason: &'static str,
    protocol: Option<String>,
    unparsable: bool,
}

impl InvalidUrl {
    pub fn message(&self) -> String {
        let protocol = self
            .protocol
            .as_ref()
            .map(|protocol| format!(": {protocol}"))
            .unwrap_or_default();
        format!(
            "Invalid preview URL ({}{protocol}; input length {}). Use an http(s) URL or a schemeless host such as localhost:5173. With preview_open, omit url when creating a new tab to open a blank tab.",
            self.reason, self.input_length
        )
    }

    /// `PreviewInvalidUrlError`, with the normalization error as its cause.
    pub fn to_wire(&self) -> Value {
        let mut cause = json!({
            "name": "PreviewUrlNormalizationError",
            "message": self.message(),
        });
        if self.unparsable {
            cause["cause"] = json!({"name": "TypeError", "message": "Invalid URL"});
        }
        let mut error = json!({
            "_tag": "PreviewInvalidUrlError",
            "inputLength": self.input_length,
            "reason": self.reason,
        });
        if let Some(protocol) = &self.protocol {
            error["protocol"] = json!(protocol);
        }
        error["cause"] = cause;
        error
    }
}

fn protocol_of(text: &str) -> Option<String> {
    let name = PROTOCOL.captures(text)?.get(1)?;
    Some(format!("{}:", name.as_str().to_lowercase()))
}

pub fn normalize(raw: &str) -> Result<String, InvalidUrl> {
    let failure = |reason, protocol, unparsable| InvalidUrl {
        input_length: raw.encode_utf16().count(),
        reason,
        protocol,
        unparsable,
    };
    let trimmed = crate::mcp_oauth::js_trim(raw);
    if trimmed.is_empty() {
        return Err(failure("empty", None, false));
    }
    let explicit = protocol_of(trimmed);
    if let Some(protocol) = explicit
        .as_deref()
        .filter(|protocol| NON_WEB_SCHEMES.contains(protocol))
    {
        return Err(failure(
            "unsupported-protocol",
            Some(protocol.to_owned()),
            false,
        ));
    }
    let use_http = LOOPBACK_PREFIX.is_match(trimmed);
    let has_scheme = WITH_AUTHORITY.is_match(trimmed)
        || (matches!(explicit.as_deref(), Some("http:" | "https:"))
            && !BARE_HOST_PORT.is_match(trimmed));
    let candidate = if has_scheme {
        trimmed.to_owned()
    } else {
        format!("{}://{trimmed}", if use_http { "http" } else { "https" })
    };
    let Ok(parsed) = url::Url::parse(&candidate) else {
        return Err(failure("parse", protocol_of(&candidate), true));
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(failure(
            "unsupported-protocol",
            Some(format!("{}:", parsed.scheme())),
            false,
        ));
    }
    let host = parsed.host_str().unwrap_or_default().trim_end_matches('.');
    // RFC 6761 keeps every *.localhost name on loopback, and Chromium resolves them there.
    let loopback = is_loopback_host(host) || is_wildcard_host(host) || host.ends_with(".localhost");
    // Parsed again rather than swapping the scheme, so an explicit :443 survives over HTTP.
    if !has_scheme
        && !use_http
        && loopback
        && let Ok(url) = url::Url::parse(&format!("http://{trimmed}"))
    {
        return Ok(url.into());
    }
    Ok(parsed.into())
}

#[cfg(test)]
mod tests {
    use super::normalize;

    #[test]
    fn typed_addresses_open_what_the_web_client_expects() {
        for (typed, opened) in [
            ("localhost:5173", "http://localhost:5173/"),
            ("app.localhost:443/x", "http://app.localhost:443/x"),
            ("example.com", "https://example.com/"),
            ("http:example.com", "http://example.com/"),
            ("http:8080", "https://http:8080/"),
            ("[::1]:80", "http://[::1]/"),
        ] {
            assert_eq!(normalize(typed).ok().as_deref(), Some(opened), "{typed}");
        }
        for typed in [
            "  ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://",
        ] {
            assert!(normalize(typed).is_err(), "{typed}");
        }
    }
}
