//! `assets.persistChatAttachments` (`persistChatAttachments` in `apps/server/src/ws.ts`): inline
//! image data URLs stored under stable, content-derived ids so retries keep their ids.

use base64::Engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::decode::PersistInput;
use super::{mime, store};
use crate::SharedState;

fn error(message: String) -> Value {
    json!({"_tag": "PersistChatAttachmentsError", "message": message})
}

fn is_base64_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
}

/// `parseBase64DataUrl`: `(mimeType, base64)` for a `data:<type>;...;base64,<payload>` URL.
fn parse_base64_data_url(data_url: &str) -> Option<(String, String)> {
    let trimmed = data_url.trim();
    if !trimmed.get(..5)?.eq_ignore_ascii_case("data:") {
        return None;
    }
    let comma = trimmed.find(',')?;
    let header = &trimmed[5..comma];
    if header.is_empty() {
        return None;
    }
    let parts: Vec<&str> = header
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() < 2 || !parts.last()?.eq_ignore_ascii_case("base64") {
        return None;
    }
    let mime_type = parts[0].to_lowercase();
    let mut base64 = String::new();
    for byte in trimmed[comma + 1..].bytes() {
        if is_base64_char(byte) {
            base64.push(byte as char);
        } else if !matches!(byte, b'\t' | b'\n' | 0x0c | b'\r' | b' ') {
            return None;
        }
    }
    if base64.is_empty() || !base64.len().is_multiple_of(4) {
        return None;
    }
    if let Some(first_pad) = base64.find('=')
        && (base64.len() - first_pad > 2 || base64[first_pad..].bytes().any(|b| b != b'='))
    {
        return None;
    }
    Some((mime_type, base64))
}

pub fn persist(state: &SharedState, input: &PersistInput) -> Result<Vec<Value>, Value> {
    let dir = state.config.attachments_dir();
    let mut persisted = Vec::with_capacity(input.attachments.len());
    for (index, attachment) in input.attachments.iter().enumerate() {
        let name = &attachment.name;
        let Some((_, base64)) = parse_base64_data_url(&attachment.data_url)
            .filter(|(mime_type, _)| *mime_type == attachment.mime_type.to_lowercase())
        else {
            return Err(error(format!(
                "Attachment {name} has an invalid image payload."
            )));
        };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&base64) else {
            return Err(error(format!("Attachment {name} is not valid base64.")));
        };
        if bytes.len() as u64 != attachment.size_bytes {
            return Err(error(format!(
                "Attachment {name} size does not match its payload."
            )));
        }
        let stable_key = format!(
            "{}:{index}:{}",
            input.message_id,
            store::hex(&Sha256::digest(&bytes))
        );
        let Some(id) = store::deterministic_id(&input.thread_id, &stable_key) else {
            return Err(error("Could not allocate an attachment identifier.".into()));
        };
        let extension = mime::infer_image_extension(&attachment.mime_type, Some(name));
        let written = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(dir.join(format!("{id}{extension}")), &bytes));
        if written.is_err() {
            return Err(error(format!("Could not persist attachment {name}.")));
        }
        persisted.push(json!({
            "type": "image",
            "id": id,
            "name": name,
            "mimeType": attachment.mime_type,
            "sizeBytes": attachment.size_bytes,
        }));
    }
    Ok(persisted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_strict_base64_data_urls() {
        assert_eq!(
            parse_base64_data_url(" data:IMAGE/png;base64,AA\nAA "),
            Some(("image/png".into(), "AAAA".into()))
        );
        assert_eq!(parse_base64_data_url("data:image/png,AAAA"), None);
        assert_eq!(parse_base64_data_url("data:image/png;base64,AAA"), None);
        assert_eq!(parse_base64_data_url("data:image/png;base64,A==="), None);
        assert_eq!(parse_base64_data_url("data:image/png;base64,AA*A"), None);
    }
}
