//! What a provider's turn item keeps when it is stored: `stripUnservedToolOutputImageBytes` and
//! `boundFileChangeForStorage`.

use serde_json::{Map, Value, json};

use super::wire::truncate_detail_value;
use crate::host::assets::mime::is_workspace_image_preview_path;

const MIME_KEYS: [&str; 4] = ["mimeType", "mime_type", "media_type", "type"];
const BODY_KEYS: [&str; 3] = ["data", "blob", "base64"];
const MAX_DEPTH: usize = 32;
const MIN_BODY_LENGTH: usize = 64;
/// `MAX_TOOL_OUTPUT_IMAGES`.
const MAX_SERVED: usize = 8;
/// `MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH`.
const MAX_SERVED_LENGTH: usize = (10_usize * 1024 * 1024).div_ceil(3) * 4;

pub(super) fn bound(item: &mut Value) {
    match item["type"].as_str() {
        Some("file_change") => {
            for key in ["diffStr", "oldStr", "newStr"] {
                if let Some(bounded) = truncate_detail_value(item.get(key)) {
                    item[key] = bounded;
                }
            }
        }
        Some("dynamic_tool") => strip_images(item),
        _ => {}
    }
}

fn strip_images(item: &mut Value) {
    let previews = previews_file(&item["viewedImagePath"]);
    if let Some(output) = item.get_mut("output") {
        strip_output(output, !previews);
    }
}

/// Does it to an item stored before, and says whether that changed it.
pub fn strip_unserved_images(item: &mut Value) -> bool {
    let before = item["output"].clone();
    if item["type"] == "dynamic_tool" {
        strip_images(item);
    }
    item["output"] != before
}

/// `viewedImagePreviewPath`.
fn previews_file(path: &Value) -> bool {
    let path = path.as_str().unwrap_or_default().trim();
    let remote = path.split_once("://").is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && !scheme.eq_ignore_ascii_case("file")
            && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    path.encode_utf16().count() <= 4096
        && !path.contains(['\r', '\n'])
        && !remote
        && is_workspace_image_preview_path(path)
}

/// The bytes of an image are kept only where clients are served them: the first few image blocks
/// of the output itself, within the size limit.
fn strip_output(output: &mut Value, serves: bool) {
    let mut left = if serves { MAX_SERVED } else { 0 };
    let mut block = |block: &mut Value, depth: usize| {
        if left > 0
            && let Some(length) = served_length(block)
        {
            left -= 1;
            if length <= MAX_SERVED_LENGTH {
                return;
            }
        }
        strip(block, None, depth);
    };
    match output {
        Value::Array(blocks) => blocks.iter_mut().for_each(|entry| block(entry, 1)),
        Value::Object(fields) if fields.get("content").is_some_and(Value::is_array) => {
            for (key, value) in fields.iter_mut() {
                match value.as_array_mut().filter(|_| key == "content") {
                    Some(blocks) => blocks.iter_mut().for_each(|entry| block(entry, 2)),
                    None => strip(value, Some(key), 1),
                }
            }
        }
        output => block(output, 0),
    }
}

/// `readToolOutputImage`: how much base64 a block clients can show carries.
fn served_length(block: &Value) -> Option<usize> {
    if block["type"] != "image" {
        return None;
    }
    let (mime, data) = match block.get("source").filter(|source| source.is_object()) {
        Some(source) if source["type"] == "base64" => (&source["media_type"], &source["data"]),
        Some(_) => return None,
        None => (&block["mimeType"], &block["data"]),
    };
    crate::provider::attachments::is_supported_image(mime.as_str()?)
        .then(|| data.as_str().map_or(0, str::len))
}

fn strip(value: &mut Value, key: Option<&str>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    match value {
        Value::Array(entries) => {
            for entry in entries {
                strip(entry, None, depth + 1);
            }
        }
        Value::Object(fields) => {
            let image = is_image(fields, key);
            let mut removed = None;
            fields.retain(|key, value| {
                let body = value
                    .as_str()
                    .filter(|_| image && BODY_KEYS.contains(&key.as_str()))
                    .filter(|text| is_base64(text));
                match body {
                    Some(text) => {
                        removed = Some(text.trim_end_matches('=').len() * 3 / 4);
                        false
                    }
                    None => {
                        strip(value, Some(key), depth + 1);
                        true
                    }
                }
            });
            if let Some(bytes) = removed {
                fields.insert("sizeBytes".into(), json!(bytes));
            }
        }
        _ => {}
    }
}

fn is_image(fields: &Map<String, Value>, key: Option<&str>) -> bool {
    let is_mime = |text: &str| {
        text.get(..6)
            .is_some_and(|start| start.eq_ignore_ascii_case("image/"))
    };
    let kind = fields.get("type");
    if key == Some("image") || kind.is_some_and(|kind| kind == "image") {
        return true;
    }
    MIME_KEYS.iter().any(|key| {
        fields
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(is_mime)
    }) && kind.is_none_or(|kind| {
        kind.as_str()
            .is_some_and(|kind| kind == "base64" || is_mime(kind))
    })
}

fn is_base64(text: &str) -> bool {
    let body = text
        .strip_suffix("==")
        .or_else(|| text.strip_suffix('='))
        .unwrap_or(text);
    text.len() >= MIN_BODY_LENGTH
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+/_-".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_served_images_keep_their_bytes() {
        let data = "A".repeat(80);
        let image = json!({"type": "image", "mimeType": "image/png", "data": data});
        let mut item = json!({"type": "dynamic_tool", "output": {
            "content": [image, {"type": "text", "text": data}],
            "details": {"image": {"base64": data}, "file": {"type": "text/plain", "data": data}},
        }});
        bound(&mut item);
        assert_eq!(item["output"]["content"][0], image);
        assert_eq!(item["output"]["details"]["image"], json!({"sizeBytes": 60}));
        assert_eq!(item["output"]["details"]["file"]["data"], json!(data));

        // The file itself is previewed, so nothing is served from the output.
        item["viewedImagePath"] = json!("shots/a.PNG");
        bound(&mut item);
        assert_eq!(
            item["output"]["content"][0],
            json!({"type": "image", "mimeType": "image/png", "sizeBytes": 60})
        );
        assert!(!previews_file(&json!("https://example.com/a.png")));
        assert!(previews_file(&json!("file:///tmp/a.png")));
    }
}
