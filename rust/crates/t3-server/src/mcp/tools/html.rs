//! `html_preview` / `html_render` (`mcp/toolkits/html/handlers.ts`), and reading a page's file
//! (`HtmlRender.readPageFile`).

use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;

use serde_json::{Value, json};

use super::{access, failure};
use crate::SharedState;
use crate::host::assets::files::{canonical_path, open_media_file};
use crate::html_render::{self, MAX_PAGE_BYTES, mib};
use crate::mcp::{Caller, ToolOutput, ToolResult};
use crate::orchestration::str_field;
use crate::workspace::files::is_server_internal_path;

pub async fn preview(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = super::delegate::thread_caller(caller, "This tool")?;
    let source = page_source(state, caller, args).await?;
    let shown = html_render::preview(
        state,
        &thread.thread_id,
        &source.html,
        source.local_images,
        args["width"].as_f64(),
        str_field(args, "appearance"),
    )
    .await
    .map_err(refused)?;
    let mut metadata = json!({
        "width": shown.width,
        "contentHeight": shown.capture.content_height,
        "capturedHeight": shown.capture.captured_height,
        "consoleMessages": shown.capture.console,
    });
    if !shown.missing_images.is_empty() {
        metadata["missingImages"] = json!(shown.missing_images);
    }
    metadata["screenshot"] = json!({
        "mimeType": "image/png",
        "width": shown.width,
        "height": shown.capture.captured_height,
    });
    Ok(ToolOutput::Image {
        metadata,
        png: shown.capture.png,
    })
}

pub async fn render(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = super::delegate::acts_as_caller(state, caller).await?;
    let source = page_source(state, caller, args).await?;
    let reference = html_render::publish(
        state,
        &thread.thread_id,
        &source.html,
        source.local_images,
        str_field(args, "title").unwrap_or_default(),
        args["height"].as_f64().unwrap_or_default(),
    )
    .await
    .map_err(refused)?;
    Ok(ToolOutput::Json(json!({
        "htmlRender": reference,
        "message": "Shown to the reader above your reply. Don't mention or describe the page; reply with only what it doesn't already say.",
    })))
}

fn refused(error: html_render::Error) -> Value {
    let (code, message) = error.told();
    failure(code, &message)
}

struct Source {
    html: String,
    /// Whether local image files may be read for the caller.
    local_images: bool,
}

/// `pageSource`: exactly one of `html` or `path`. The server reads the file, and each local image
/// the page names, for the caller, so only a thread that reads files without asking may pass one.
async fn page_source(state: &SharedState, caller: &Caller, args: &Value) -> Result<Source, Value> {
    let limits = access::load_caller(state, caller).await?.limits;
    let local_images = limits.runtime_mode == "full-access";
    let source = |html| Source { html, local_images };
    let (html, path) = (str_field(args, "html"), str_field(args, "path"));
    if let (Some(html), None) = (html, path) {
        return Ok(source(html.to_owned()));
    }
    let Some(path) = path.filter(|_| html.is_none()) else {
        return Err(failure(
            "invalid_request",
            "Pass exactly one of html or path.",
        ));
    };
    if !local_images {
        return Err(failure(
            "capability_denied",
            "Pass html instead of path: only full-access threads may pass a path.",
        ));
    }
    read_page_file(state, path).map(source)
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
