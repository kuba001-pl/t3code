//! Images in a dynamic tool's output (`toolOutputImages` in `@t3tools/shared/toolOutput`):
//! raster types only, so agent SVG/HTML is never served inline.

use rusqlite::OptionalExtension;
use serde_json::Value;

use crate::SharedState;

const MAX_IMAGES: usize = 8;
/// `MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH`: `ceil(10 MiB / 3) * 4`.
const MAX_BASE64_LENGTH: usize = (10 * 1024 * 1024usize).div_ceil(3) * 4;

const SUPPORTED: &[&str] = &["image/gif", "image/jpeg", "image/png", "image/webp"];

/// `readToolOutputImage`: `(mimeType, data)`.
fn read_block(block: &Value) -> Option<(String, Option<&str>)> {
    if block.get("type")?.as_str()? != "image" {
        return None;
    }
    let source = block.get("source").filter(|s| s.is_object());
    if let Some(source) = source
        && source.get("type").and_then(Value::as_str) != Some("base64")
    {
        return None;
    }
    let (mime, data) = match source {
        Some(source) => (source.get("media_type"), source.get("data")),
        None => (block.get("mimeType"), block.get("data")),
    };
    let mime = mime?.as_str()?.to_lowercase();
    SUPPORTED
        .contains(&mime.as_str())
        .then(|| (mime, data.and_then(Value::as_str)))
}

/// `toolOutputImages`, in asset-index order.
pub fn images(output: &Value) -> Vec<(String, Option<&str>)> {
    let blocks: Vec<&Value> = match output {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) if map.get("content").is_some_and(Value::is_array) => {
            map["content"].as_array().expect("array").iter().collect()
        }
        other => vec![other],
    };
    blocks
        .into_iter()
        .filter_map(read_block)
        .take(MAX_IMAGES)
        .collect()
}

/// `omitToolOutputImageData`.
pub fn without_data(output: &Value) -> Value {
    let omit = |block: &Value| match read_block(block) {
        Some((mime, Some(_))) => serde_json::json!({"type": "image", "mimeType": mime}),
        _ => block.clone(),
    };
    match output {
        Value::Array(blocks) => Value::Array(blocks.iter().map(omit).collect()),
        Value::Object(map) if map.get("content").is_some_and(Value::is_array) => {
            let mut out = output.clone();
            if let Some(blocks) = out["content"].as_array_mut() {
                blocks.iter_mut().for_each(|block| *block = omit(block));
            }
            out
        }
        other => omit(other),
    }
}

/// Node's `Buffer.from(data, "base64")`: lenient, standard or URL alphabet, stops at padding.
fn decode_lenient(data: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in data.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    out
}

/// The `index`th image of the thread's dynamic tool item, when it has inline data.
pub async fn read(
    state: &SharedState,
    thread_id: &str,
    item_id: &str,
    index: u64,
) -> rusqlite::Result<Option<(String, Vec<u8>)>> {
    let (thread_id, item_id) = (thread_id.to_owned(), item_id.to_owned());
    let payload: Option<String> = state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_turn_items
                     WHERE turn_item_id = ?1 AND thread_id = ?2",
                    rusqlite::params![item_id, thread_id],
                    |row| row.get(0),
                )
                .optional()
        })
        .await?;
    let Some(item) = payload.and_then(|text| serde_json::from_str::<Value>(&text).ok()) else {
        return Ok(None);
    };
    if item.get("type").and_then(Value::as_str) != Some("dynamic_tool") {
        return Ok(None);
    }
    let output = item.get("output").cloned().unwrap_or(Value::Null);
    let images = images(&output);
    let Some((mime, Some(data))) = usize::try_from(index).ok().and_then(|i| images.get(i)) else {
        return Ok(None);
    };
    if data.len() > MAX_BASE64_LENGTH {
        return Ok(None);
    }
    Ok(Some((mime.clone(), decode_lenient(data))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_raster_images_in_order() {
        let output = json!({"content": [
            {"type": "text", "text": "x"},
            {"type": "image", "mimeType": "image/svg+xml", "data": "AA=="},
            {"type": "image", "mimeType": "IMAGE/PNG", "data": "AAEC"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/webp", "data": "AQ=="}},
        ]});
        let found = images(&output);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].0, "image/png");
        assert_eq!(decode_lenient(found[0].1.unwrap()), vec![0, 1, 2]);
        assert_eq!(decode_lenient("AQ=="), vec![1]);
        assert_eq!(MAX_BASE64_LENGTH, 13_981_016);
    }
}
