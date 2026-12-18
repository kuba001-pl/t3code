//! `html_preview` / `html_render` (`mcp/toolkits/html/handlers.ts`). Only choosing and reading
//! the page source is ported (`pageSource`, `HtmlRender.readPageFile`); the headless Chrome
//! screenshot and the published render are not.

use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;

use serde_json::Value;

use super::{access, failure};
use crate::SharedState;
use crate::host::assets::files::{canonical_path, open_media_file};
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::workspace::files::is_server_internal_path;

const MIB: u64 = 1024 * 1024;
const MAX_PAGE_BYTES: u64 = 25 * MIB;

pub async fn preview(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::delegate::thread_caller(caller, "This tool")?;
    page_source(state, caller, args).await?;
    Err(failure(
        "orchestration_error",
        "html_preview is not available on this server yet.",
    ))
}

pub async fn render(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::delegate::acts_as_caller(state, caller).await?;
    page_source(state, caller, args).await?;
    Err(failure(
        "orchestration_error",
        "html_render is not available on this server yet.",
    ))
}

/// `pageSource`: exactly one of `html` or `path`, and a path only from a full-access thread, since
/// the server reads it for the caller.
async fn page_source(state: &SharedState, caller: &Caller, args: &Value) -> Result<String, Value> {
    let limits = access::load_caller(state, caller).await?.limits;
    let (html, path) = (str_field(args, "html"), str_field(args, "path"));
    if let (Some(html), None) = (html, path) {
        return Ok(html.to_owned());
    }
    let Some(path) = path.filter(|_| html.is_none()) else {
        return Err(failure(
            "invalid_request",
            "Pass exactly one of html or path.",
        ));
    };
    if limits.runtime_mode != "full-access" {
        return Err(failure(
            "capability_denied",
            "Pass html instead of path: only full-access threads may pass a path.",
        ));
    }
    read_page_file(state, path)
}

/// `HtmlRender.readPageFile`: a regular, singly linked `.html` file outside the server's own
/// folders that starts like a page.
fn read_page_file(state: &SharedState, path: &str) -> Result<String, Value> {
    let unreadable = || {
        failure(
            "invalid_request",
            &format!(
                "{path} is not a readable HTML document. Pass an absolute path to a regular .html file that starts with <!doctype html> or <html>, or pass html instead."
            ),
        )
    };
    let network = path.len() >= 2
        && path.as_bytes()[..2]
            .iter()
            .all(|b| matches!(b, b'/' | b'\\'));
    if !path.starts_with('/') || network {
        return Err(unreadable());
    }
    let real = canonical_path(path).map_err(|_| unreadable())?;
    let lower = real.to_ascii_lowercase();
    if !(lower.ends_with(".html") || lower.ends_with(".htm"))
        || is_server_internal_path(state, &real)
    {
        return Err(unreadable());
    }
    let Some(mut media) = open_media_file(&real, None).map_err(|_| unreadable())? else {
        return Err(unreadable());
    };
    if media.info.nlink() != 1 {
        return Err(unreadable());
    }
    let size = media.info.size();
    if size > MAX_PAGE_BYTES {
        #[allow(clippy::cast_precision_loss)]
        let mib = |bytes: u64| format!("{:.1} MiB", bytes as f64 / MIB as f64);
        return Err(failure(
            "invalid_request",
            &format!(
                "{path} is {}; a page must be at most {}.",
                mib(size),
                mib(MAX_PAGE_BYTES)
            ),
        ));
    }
    let mut bytes = Vec::new();
    (&mut media.file)
        .take(size)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    let html = String::from_utf8_lossy(&bytes).into_owned();
    starts_like_page(&html)
        .then_some(html)
        .ok_or_else(unreadable)
}

/// `HTML_DOCUMENT_START`: `/^\s*<(?:!doctype\s+html|html)[\s>]/i`.
fn starts_like_page(html: &str) -> bool {
    let rest = html.trim_start().to_ascii_lowercase();
    let Some(rest) = rest.strip_prefix('<') else {
        return false;
    };
    let after = if let Some(doctype) = rest.strip_prefix("!doctype") {
        let html = doctype.trim_start();
        if html.len() == doctype.len() {
            return false;
        }
        html.strip_prefix("html")
    } else {
        rest.strip_prefix("html")
    };
    after
        .and_then(|after| after.chars().next())
        .is_some_and(|next| next == '>' || next.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::starts_like_page;

    #[test]
    fn page_starts() {
        assert!(starts_like_page("  <!DOCTYPE html>\n<html>"));
        assert!(starts_like_page("<html lang=en>"));
        assert!(!starts_like_page("<!doctypehtml>"));
        assert!(!starts_like_page("<htmlx>"));
        assert!(!starts_like_page("SECRET=1"));
    }
}
