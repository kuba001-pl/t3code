//! What a message's attachments become in an Antigravity prompt (`buildAntigravityPrompt`). The
//! message's text already names their paths.

use std::io::Read as _;
use std::path::Path;

use base64::Engine as _;
use serde_json::{Value, json};

use super::super::attachments::{image_mime_from_bytes, resolve_path};

const MIB: u64 = 1024 * 1024;
const MAX_IMAGE: u64 = 10 * MIB;
const MAX_AUDIO: u64 = 20 * MIB;
const MAX_TEXT: u64 = MIB;
const MAX_TOTAL: u64 = 50 * MIB;

const IMAGES: [&str; 4] = ["image/bmp", "image/jpeg", "image/png", "image/webp"];
const AUDIO: [&str; 11] = [
    "audio/aac",
    "audio/flac",
    "audio/mp3",
    "audio/mpeg",
    "audio/mp4",
    "audio/m4a",
    "audio/x-m4a",
    "audio/ogg",
    "audio/wav",
    "audio/x-wav",
    "audio/webm",
];
const TEXT: [&str; 8] = [
    "application/json",
    "application/ld+json",
    "application/javascript",
    "application/typescript",
    "application/xml",
    "application/yaml",
    "application/x-yaml",
    "application/x-sh",
];
const TEXT_EXTENSIONS: [&str; 46] = [
    "txt", "md", "mdx", "json", "jsonl", "yaml", "yml", "toml", "xml", "csv", "tsv", "js", "jsx",
    "mjs", "cjs", "ts", "tsx", "html", "css", "scss", "less", "py", "rs", "go", "java", "kt",
    "swift", "c", "h", "cc", "cpp", "hpp", "cs", "rb", "php", "sh", "bash", "zsh", "sql",
    "graphql", "svelte", "vue", "log", "diff", "patch", "ini",
];

fn is_text(mime: &str, name: &str) -> bool {
    let extension = Path::new(name)
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase());
    mime.starts_with("text/")
        || TEXT.contains(&mime)
        || extension.is_some_and(|extension| {
            extension == "conf" || TEXT_EXTENSIONS.contains(&extension.as_str())
        })
}

/// UTF-8, or UTF-16 with a byte order mark; `None` for another encoding or binary data.
fn decode(bytes: &[u8]) -> Option<String> {
    let units = |bytes: &[u8], unit: fn([u8; 2]) -> u16| {
        let (pairs, rest) = bytes.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();
        rest.is_empty()
            .then(|| String::from_utf16(&units).ok())
            .flatten()
    };
    let text = match bytes {
        [0xff, 0xfe, rest @ ..] => units(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => units(rest, u16::from_be_bytes),
        bytes => {
            let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
            String::from_utf8(bytes.to_vec()).ok()
        }
    }?;
    (!text.contains('\0')).then_some(text)
}

/// The native blocks, in the attachments' order. `takes` is the agent's `promptCapabilities`.
pub(in super::super) fn attachment_blocks(
    dir: &Path,
    attachments: &[Value],
    takes: &Value,
) -> Result<Vec<Value>, String> {
    let mut blocks = Vec::new();
    let mut total = 0;
    for attachment in attachments {
        let field = |key: &str| attachment[key].as_str().unwrap_or_default();
        let name = field("name");
        let mime = field("mimeType").split(';').next().unwrap_or_default();
        let mime = mime.trim().to_lowercase();
        let mime = mime.as_str();
        let is_file = attachment["type"] == "file";
        let image = attachment["type"] == "image" && IMAGES.contains(&mime);
        let audio = is_file && AUDIO.contains(&mime);
        let pdf = is_file && mime == "application/pdf";
        let native = if is_file {
            // A folded paste stays a path, so the agent can search it without taking it all.
            attachment["source"]["_tag"] != "pasted-text"
                && if audio {
                    takes["audio"] == true
                } else {
                    (pdf || is_text(mime, name)) && takes["embeddedContext"] == true
                }
        } else {
            image && takes["image"] == true
        };
        let path =
            resolve_path(dir, attachment).ok_or_else(|| format!("Invalid attachment '{name}'."))?;
        let unreadable = || format!("Could not read attachment '{name}'.");
        let info = std::fs::metadata(&path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .ok_or_else(unreadable)?;
        if !native {
            continue;
        }
        let size = info.len();
        let limit = match (image, audio, pdf) {
            (true, ..) => MAX_IMAGE,
            (_, true, _) => MAX_AUDIO,
            (_, _, true) => MAX_TOTAL,
            _ => MAX_TEXT,
        };
        if size > limit || total + size > MAX_TOTAL {
            if is_file {
                continue;
            }
            return Err(format!(
                "Image '{name}' is too large. Antigravity accepts images up to 10 MiB and 50 MiB of native attachments per message."
            ));
        }
        let uri = reqwest::Url::from_file_path(&path)
            .map_err(|()| format!("Invalid attachment '{name}'."))?
            .to_string();
        if pdf {
            total += size;
            blocks.push(json!({"type": "resource_link", "uri": uri, "name": name,
                "mimeType": mime, "size": size}));
            continue;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
            .map_err(|_| unreadable())?;
        let read = bytes.len() as u64;
        if read > limit || total + read > MAX_TOTAL {
            return Err(format!(
                "Attachment '{name}' changed while being read and is too large."
            ));
        }
        let data = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        if image {
            let mime = image_mime_from_bytes(&bytes).unwrap_or(mime);
            blocks.push(json!({"type": "image", "data": data(&bytes), "mimeType": mime}));
        } else if audio {
            blocks.push(json!({"type": "audio", "data": data(&bytes), "mimeType": mime}));
        } else {
            let Some(text) = decode(&bytes) else {
                continue;
            };
            blocks.push(json!({"type": "resource",
                "resource": {"uri": uri, "mimeType": mime, "text": text}}));
        }
        total += read;
    }
    Ok(blocks)
}
