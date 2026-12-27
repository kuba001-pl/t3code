//! Claude's user message with attachments (`makeClaudeUserMessageWithAttachments`,
//! `estimateClaudePdfPages` and the attachment budget in `ClaudeAdapterV2.ts`): images and small
//! PDFs go in as base64 blocks while the session's budget (28 MiB, 100 PDF pages) lasts; every
//! attachment's saved path is in the text block, which comes last.

use std::path::Path;

use base64::Engine;
use serde_json::{Value, json};

use super::attachments as files;

const MAX_BYTES: i64 = 28 * 1024 * 1024;
const MAX_PAGES: i64 = 100;
/// `PROVIDER_SEND_TURN_MAX_FILE_BYTES`.
const MAX_FILE_BYTES: i64 = 50 * 1024 * 1024;
const SUPPORTED_IMAGE_TYPES: &[&str] = &["image/gif", "image/jpeg", "image/png", "image/webp"];

/// The message content and what it takes from the session's attachment budget.
pub struct UserContent {
    pub content: Value,
    pub bytes: i64,
    pub pages: i64,
}

impl UserContent {
    /// Text of T3's own, which takes nothing from the budget.
    pub fn text(text: &str) -> Self {
        Self {
            content: json!([{"type": "text", "text": text}]),
            bytes: 0,
            pages: 0,
        }
    }
}

fn byte_len(value: &Value) -> i64 {
    serde_json::to_string(value).map_or(0, |text| text.len() as i64)
}

/// `claudeRetainedBudget`: what the entries a compaction kept still count.
pub(super) fn retained_budget(entries: &[&Value]) -> Value {
    let (mut bytes, mut pages) = (0, 0);
    for entry in entries {
        let content = if entry["attachment"]["type"] == "queued_command" {
            &entry["attachment"]["prompt"]
        } else if entry["type"] == "user" {
            &entry["message"]["content"]
        } else {
            continue;
        };
        if content.is_string() {
            bytes += byte_len(content);
        }
        let blocks: Vec<&Value> = content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] != "tool_result")
            .collect();
        if blocks.is_empty() {
            continue;
        }
        bytes += byte_len(&json!(blocks));
        for document in blocks.iter().filter(|block| block["type"] == "document") {
            pages += document["source"]["data"]
                .as_str()
                .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
                .and_then(|data| estimate_pdf_pages(&data))
                .unwrap_or(MAX_PAGES);
        }
    }
    json!({"bytesUsed": bytes, "pagesUsed": pages})
}

/// `makeClaudeUserMessage(WithAttachments)` content, given the budget already used.
pub fn user_content(
    dir: &Path,
    text: &str,
    attachments: &[Value],
    used_bytes: i64,
    used_pages: i64,
) -> Result<UserContent, String> {
    if attachments.is_empty() {
        let content = json!(text);
        return Ok(UserContent {
            bytes: byte_len(&content),
            content,
            pages: 0,
        });
    }
    let text = files::text_with_paths(text, attachments, dir);
    let mut bytes = byte_len(&json!([{"type": "text", "text": text}]));
    let mut pages = 0i64;
    let remaining_bytes = |bytes: i64| MAX_BYTES - used_bytes - bytes;
    let mut images: Vec<Option<Value>> = vec![None; attachments.len()];
    for (index, attachment) in attachments.iter().enumerate() {
        if attachment["type"] != "image" {
            continue;
        }
        let mime_type = attachment["mimeType"].as_str().unwrap_or_default();
        if !SUPPORTED_IMAGE_TYPES.contains(&mime_type) {
            return Err(format!(
                "Unsupported Claude image attachment type '{mime_type}'"
            ));
        }
        let id = attachment["id"].as_str().unwrap_or_default();
        let path = files::resolve_path(dir, attachment)
            .ok_or_else(|| format!("Invalid attachment id '{id}'"))?;
        let data = std::fs::read(&path).map_err(|_| format!("Failed to read attachment '{id}'"))?;
        let retained = 4 * (data.len() as u64).div_ceil(3) as i64 + 128;
        if retained > remaining_bytes(bytes) {
            continue;
        }
        bytes += retained;
        let media_type = files::image_mime_from_bytes(&data)
            .filter(|sniffed| SUPPORTED_IMAGE_TYPES.contains(sniffed))
            .unwrap_or(mime_type);
        images[index] = Some(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": base64::engine::general_purpose::STANDARD.encode(&data),
            },
        }));
    }
    let mut content = Vec::new();
    for (index, attachment) in attachments.iter().enumerate() {
        if attachment["type"] == "file" {
            if let Some((block, retained, page_count)) = pdf_block(
                dir,
                attachment,
                remaining_bytes(bytes),
                MAX_PAGES - used_pages - pages,
            ) {
                pages += page_count;
                bytes += retained;
                content.push(block);
            }
            continue;
        }
        if let Some(image) = images[index].take() {
            content.push(image);
        }
    }
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    Ok(UserContent {
        content: Value::Array(content),
        bytes,
        pages,
    })
}

/// A PDF small enough for the remaining budget, with a page count Claude's limit can be checked
/// against: `(block, retained bytes, pages)`.
fn pdf_block(
    dir: &Path,
    attachment: &Value,
    remaining_bytes: i64,
    remaining_pages: i64,
) -> Option<(Value, i64, i64)> {
    let mime_type = attachment["mimeType"]
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    let mime_type = mime_type.split(';').next().unwrap_or_default().trim();
    if remaining_pages <= 0
        || mime_type != "application/pdf"
        || attachment["source"]["_tag"] == "pasted-text"
    {
        return None;
    }
    let path = files::resolve_path(dir, attachment)?;
    let limit = MAX_FILE_BYTES
        .min(20 * 1024 * 1024)
        .min(((remaining_bytes - 1024) * 3).div_euclid(4));
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() as i64 > limit || limit <= 0 {
        return None;
    }
    let data = std::fs::read(&path).ok()?;
    if data.len() as i64 > limit {
        return None;
    }
    let page_count = estimate_pdf_pages(&data)?;
    let retained = 4 * (data.len() as u64).div_ceil(3) as i64 + 128;
    if page_count <= 0 || page_count > remaining_pages || retained > remaining_bytes {
        return None;
    }
    Some((
        json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": "application/pdf",
                "data": base64::engine::general_purpose::STANDARD.encode(&data),
            },
        }),
        retained,
        page_count,
    ))
}

fn delimiter(byte: u8) -> bool {
    byte <= 32 || b"()<>[]{}/%".contains(&byte)
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

/// `estimateClaudePdfPages`: pages only from an explicit, uncompressed page tree whose
/// `/Count` agrees with the visible page objects; streams are never decoded.
pub fn estimate_pdf_pages(bytes: &[u8]) -> Option<i64> {
    if bytes.len() > 20 * 1024 * 1024 || !bytes.starts_with(b"%PDF-") {
        return None;
    }
    let tail = &bytes[bytes.len().saturating_sub(1024)..];
    find(tail, b"%%EOF", 0)?;
    let (mut pages, mut count) = (0i64, 0i64);
    let (mut catalog, mut page_tree) = (false, false);
    let mut previous: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if byte <= 32 {
            i += 1;
            continue;
        }
        if previous == b"/Type" && byte != b'/' {
            return None;
        }
        if previous == b"/Kids" {
            if byte != b'[' {
                return None;
            }
            previous.clear();
        }
        if byte == b'(' {
            let mut depth = 1;
            i += 1;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'\\' => i += 1,
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 {
                return None;
            }
            previous.clear();
            continue;
        }
        if byte == b'<' && bytes.get(i + 1) != Some(&b'<') {
            i = find(bytes, b">", i + 1)? + 1;
            previous.clear();
            continue;
        }
        if byte == b'<' {
            i += 2;
            previous.clear();
            continue;
        }
        if delimiter(byte) && byte != b'/' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && !delimiter(bytes[i]) {
            i += 1;
        }
        if i - start > 64 {
            return None;
        }
        let token = &bytes[start..i];
        if token.contains(&b'#')
            || [&b"/ObjStm"[..], b"/XRef", b"/Encrypt", b"/Prev"].contains(&token)
        {
            return None;
        }
        if token == b"stream" {
            i = find(bytes, b"endstream", i)? + 9;
            previous.clear();
            continue;
        }
        if previous == b"/Type" {
            match token {
                b"/Page" => pages += 1,
                b"/Catalog" => catalog = true,
                b"/Pages" => page_tree = true,
                _ => {}
            }
        }
        if previous == b"/Count" {
            let valid = (1..=9).contains(&token.len())
                && token[0] != b'0'
                && token.iter().all(u8::is_ascii_digit);
            if !valid {
                return None;
            }
            let mut next = i;
            while next < bytes.len() {
                if bytes[next] <= 32 {
                    next += 1;
                } else if bytes[next] == b'%' {
                    while next < bytes.len() && bytes[next] != b'\n' && bytes[next] != b'\r' {
                        next += 1;
                    }
                } else {
                    break;
                }
            }
            // A second scalar is an indirect reference, not a direct page count.
            if next < bytes.len() && !delimiter(bytes[next]) {
                return None;
            }
            let value: i64 = std::str::from_utf8(token).ok()?.parse().ok()?;
            count = count.max(value);
        }
        previous = token.to_vec();
    }
    (catalog && page_tree && pages > 0 && count == pages).then_some(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_explicit_page_trees_only() {
        let pdf = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R >> endobj\n%%EOF\n";
        assert_eq!(estimate_pdf_pages(pdf), Some(1));
        let indirect = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 4 0 R >> endobj\n3 0 obj << /Type /Page >> endobj\n%%EOF\n";
        assert_eq!(estimate_pdf_pages(indirect), None);
        assert_eq!(estimate_pdf_pages(b"%PDF-1.4 no eof"), None);
    }
}
